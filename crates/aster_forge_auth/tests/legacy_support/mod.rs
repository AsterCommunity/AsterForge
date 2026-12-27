//! The test product's legacy recovery codes (feature `legacy-recovery-codes`): rows in its own
//! table, consumed by one conditional update and deleted by one statement.
#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use aster_forge_auth::AccountId;
use aster_forge_auth::mfa::{
    LegacyRecoveryCodeOutcome, LegacyRecoveryCodes, LegacyRecoveryCodesError,
    LegacyRecoveryCodesFuture,
};
use aster_forge_db::transaction::TransactionRef;
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};
use sea_orm_migration::prelude::*;

/// The product's legacy table: `(id, account_id, code, used_at)`.
const LEGACY_TABLE: &str = "legacy_recovery_codes";

/// The product's hook failed on demand.
#[derive(Debug, thiserror::Error)]
#[error("the test product's legacy code hook failed")]
pub struct LegacyFailed;

/// The test product's hook and what it did.
#[derive(Clone, Default)]
pub struct LegacyCodes {
    pub verify_calls: Arc<AtomicU32>,
    pub delete_calls: Arc<AtomicU32>,
    pub fail_verify: Arc<AtomicBool>,
    pub fail_delete: Arc<AtomicBool>,
}

fn boxed(error: impl std::error::Error + Send + Sync + 'static) -> LegacyRecoveryCodesError {
    Box::new(error)
}

/// The placeholder of the `n`th bound value on `backend`.
fn ph(backend: DatabaseBackend, n: usize) -> String {
    match backend {
        DatabaseBackend::Postgres => format!("${n}"),
        _ => "?".to_owned(),
    }
}

impl LegacyRecoveryCodes for LegacyCodes {
    fn verify_and_consume_in<'a>(
        &'a self,
        txn: TransactionRef<'a>,
        account: AccountId,
        code: &'a str,
    ) -> LegacyRecoveryCodesFuture<'a, LegacyRecoveryCodeOutcome> {
        Box::pin(async move {
            self.verify_calls.fetch_add(1, Ordering::SeqCst);
            if self.fail_verify.load(Ordering::SeqCst) {
                return Err(boxed(LegacyFailed));
            }
            let backend = txn.get_database_backend();
            let normalized: String = code
                .chars()
                .filter(|character| !character.is_whitespace() && *character != '-')
                .collect::<String>()
                .to_ascii_uppercase();
            let rows = txn
                .query_all_raw(Statement::from_sql_and_values(
                    backend,
                    format!(
                        "SELECT id FROM {LEGACY_TABLE} WHERE account_id = {} AND code = {} AND \
                         used_at IS NULL ORDER BY id",
                        ph(backend, 1),
                        ph(backend, 2)
                    ),
                    [account.get().into(), normalized.into()],
                ))
                .await
                .map_err(boxed)?;
            let Some(row) = rows.first() else {
                return Ok(LegacyRecoveryCodeOutcome::NotMatched);
            };
            let id: i64 = row.try_get_by_index(0).map_err(boxed)?;
            let updated = txn
                .execute_raw(Statement::from_sql_and_values(
                    backend,
                    format!(
                        "UPDATE {LEGACY_TABLE} SET used_at = {} WHERE id = {} AND used_at IS \
                         NULL",
                        ph(backend, 1),
                        ph(backend, 2)
                    ),
                    ["used".into(), id.into()],
                ))
                .await
                .map_err(boxed)?;
            Ok(if updated.rows_affected() == 1 {
                LegacyRecoveryCodeOutcome::Consumed
            } else {
                LegacyRecoveryCodeOutcome::NotMatched
            })
        })
    }

    fn delete_all_in<'a>(
        &'a self,
        txn: TransactionRef<'a>,
        account: AccountId,
    ) -> LegacyRecoveryCodesFuture<'a, u64> {
        Box::pin(async move {
            self.delete_calls.fetch_add(1, Ordering::SeqCst);
            if self.fail_delete.load(Ordering::SeqCst) {
                return Err(boxed(LegacyFailed));
            }
            let backend = txn.get_database_backend();
            let deleted = txn
                .execute_raw(Statement::from_sql_and_values(
                    backend,
                    format!(
                        "DELETE FROM {LEGACY_TABLE} WHERE account_id = {}",
                        ph(backend, 1)
                    ),
                    [account.get().into()],
                ))
                .await
                .map_err(boxed)?;
            Ok(deleted.rows_affected())
        })
    }
}

/// The product's legacy table, empty; it must not exist yet. `code` is compared byte for byte
/// on every backend, as the product's own codes are.
pub async fn create_legacy(db: &DatabaseConnection) {
    let backend = db.get_database_backend();
    let table = Table::create()
        .table(Alias::new(LEGACY_TABLE))
        .col(
            ColumnDef::new(Alias::new("id"))
                .big_integer()
                .not_null()
                .primary_key(),
        )
        .col(
            ColumnDef::new(Alias::new("account_id"))
                .big_integer()
                .not_null(),
        )
        .col(aster_forge_db_migration::ddl::binary_key(backend, "code", 64).not_null())
        .col(aster_forge_db_migration::ddl::short_text("used_at", 16).null())
        .to_owned();
    db.execute(&table)
        .await
        .expect("the product's legacy table");
}

/// One unused legacy code of `account`, keyed `id`.
pub async fn insert_legacy(db: &DatabaseConnection, id: i64, account: AccountId, code: &str) {
    let backend = db.get_database_backend();
    db.execute_raw(Statement::from_sql_and_values(
        backend,
        format!(
            "INSERT INTO {LEGACY_TABLE} (id, account_id, code, used_at) VALUES ({}, {}, {}, NULL)",
            ph(backend, 1),
            ph(backend, 2),
            ph(backend, 3)
        ),
        [id.into(), account.get().into(), code.into()],
    ))
    .await
    .expect("a legacy code");
}

/// The product's legacy table holding `codes`, all unused. The table must not exist yet.
pub async fn seed_legacy(db: &DatabaseConnection, codes: &[(AccountId, &str)]) {
    create_legacy(db).await;
    for (index, (account, code)) in codes.iter().enumerate() {
        let id: i64 = std::convert::TryFrom::try_from(index).expect("a small index");
        let id = id + 1;
        insert_legacy(db, id, *account, code).await;
    }
}

/// The account's unused legacy codes.
pub async fn legacy_unused(db: &DatabaseConnection, account: AccountId) -> i64 {
    let backend = db.get_database_backend();
    db.query_one_raw(Statement::from_sql_and_values(
        backend,
        format!(
            "SELECT COUNT(*) FROM {LEGACY_TABLE} WHERE account_id = {} AND used_at IS NULL",
            ph(backend, 1)
        ),
        [account.get().into()],
    ))
    .await
    .expect("the legacy codes")
    .expect("a count row")
    .try_get_by_index(0)
    .expect("count")
}
