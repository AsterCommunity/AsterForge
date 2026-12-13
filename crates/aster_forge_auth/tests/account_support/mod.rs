//! Accounts for the tests of the tables that reference them (MFA, verification, cooldowns): rows
//! with the ids a test names, and the lock a product's transaction takes first.
#![expect(
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use aster_forge_auth::accounts::{AccountLock, AccountStore, Held};
use aster_forge_auth::stage::{NoAccount, Open};
use aster_forge_auth::{ACCOUNTS_TABLE, AccountId, AccountPublicId, AuthTxn};
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement, Value};

/// A live account that may sign in for each of `ids` that has no row yet, written with its id as
/// an import writes it (`user<id>`, `user<id>@example.com`). The tests name fixed ids, which a
/// table's own sequence would not produce; none of them creates accounts through the store.
pub async fn seed_accounts(db: &DatabaseConnection, ids: &[AccountId]) {
    let backend = db.get_database_backend();
    let at = chrono::DateTime::from_timestamp(1_700_000_000, 0).expect("time");
    for id in ids {
        let exists = db
            .query_one_raw(Statement::from_string(
                backend,
                format!("SELECT id FROM {ACCOUNTS_TABLE} WHERE id = {id}"),
            ))
            .await
            .expect("query")
            .is_some();
        if exists {
            continue;
        }
        let placeholders = (1..=10)
            .map(|index| match backend {
                DatabaseBackend::Postgres => format!("${index}"),
                _ => "?".to_owned(),
            })
            .collect::<Vec<_>>()
            .join(", ");
        let values: [Value; 10] = [
            id.get().into(),
            AccountPublicId::generate().to_string().into(),
            format!("user{id}").into(),
            format!("user{id}@example.com").into(),
            "assumed".into(),
            "active".into(),
            false.into(),
            1_i64.into(),
            at.into(),
            at.into(),
        ];
        db.execute_raw(Statement::from_sql_and_values(
            backend,
            format!(
                "INSERT INTO {ACCOUNTS_TABLE} (id, public_id, username, email, email_standing, \
                 status, must_change_password, session_version, created_at, updated_at) \
                 VALUES ({placeholders})"
            ),
            values,
        ))
        .await
        .expect("an account row");
    }
}

/// `account`, locked through the account store as the first statement of the transaction: the
/// witness every store that needs an account takes.
pub async fn hold<'t>(
    accounts: &AccountStore,
    auth: AuthTxn<'t, Open, NoAccount>,
    account: AccountId,
) -> Held<'t> {
    match accounts.lock(auth, account).await.expect("lock") {
        AccountLock::Held(held) => held,
        AccountLock::NotFound => panic!("account {account} is not seeded"),
    }
}
