//! Recovery codes in the MFA store: replacing the account's set, and using one code once.

use aster_forge_db::clock::TxnClock;
use aster_forge_db::lock::{KeyOrdered, LockedOne, LockingSelect as _};
use aster_forge_db::transaction::InTransaction;
use chrono::{DateTime, Utc};
use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait as _, Condition, EntityTrait as _, QueryFilter as _, Set};

use crate::accounts::Held;
use crate::mfa::budget::SecondFactorBudget;
use crate::mfa::recovery::{RecoveryCodeHash, RecoveryCodes};
use crate::shared::setting::RecoveryCodeCount;
use crate::stage::Mfa;
use crate::{AuthTxn, Precedes};

#[cfg(doc)]
use super::MfaStoreError;
use super::entity::recovery_code;
use super::error::database;
use super::{
    LegacyHook, MfaStore, Now, Result, SecondFactorOutcome, admit, ensure_factor, lock_factor,
    logged_outcome, outcome,
};

impl MfaStore {
    /// Replaces the account's recovery codes with `count` new ones
    /// ([`DEFAULT_RECOVERY_CODES`](crate::mfa::DEFAULT_RECOVERY_CODES) is the usual count) and
    /// returns them, to show once.
    ///
    /// The old codes are deleted before the new ones are inserted, in the auth transaction. On
    /// an error, return it from the transaction callback so the transaction rolls
    /// back: committing could keep the deletion without the new codes. Cancelling the whole
    /// transaction call rolls back too, but cancelling only this method's future
    /// inside the callback (a `timeout` around it, say) does not end the transaction: return that
    /// timeout from the callback as an error, never swallow it and return `Ok`. Show the codes only
    /// after the transaction call returned `Ok` (committed), so the user never writes down codes
    /// that were not stored.
    ///
    /// With feature `legacy-recovery-codes` and a product hook installed
    /// (`MfaStore::with_legacy_recovery_codes`), the account's legacy recovery codes are deleted
    /// in the same transaction: replacing the codes leaves the legacy path for good.
    ///
    /// # Errors
    ///
    /// [`MfaStoreError::Clock`], [`MfaStoreError::Database`] and, with the hook, the product's
    /// error (`MfaStoreError::LegacyRecoveryCodes`).
    pub async fn replace_recovery_codes_in<S: Precedes<Mfa>>(
        &self,
        held: Held<'_, S>,
        count: RecoveryCodeCount,
    ) -> Result<RecoveryCodes> {
        Self::replace_recovery_code_rows(held, &self.clock, &self.legacy, count).await
    }

    /// [`Self::replace_recovery_codes_in`] with the store's clock as a [`TxnClock`]: it reads
    /// only after the factor row's lock, with its witness (#852).
    pub(in crate::mfa) async fn replace_recovery_code_rows<S: Precedes<Mfa>>(
        held: Held<'_, S>,
        clock: &TxnClock,
        legacy: &LegacyHook,
        count: RecoveryCodeCount,
    ) -> Result<RecoveryCodes> {
        let held = held.advance::<Mfa>();
        let txn = held.auth();
        let account = txn.account();
        let db = &txn.transaction();
        let factor = ensure_factor(db, account).await?;
        let now = Now::read(clock, &factor)?;
        let (codes, hashes) = RecoveryCodes::generate(count);
        // Several rows: in key order (#543), under the factor row's lock.
        KeyOrdered::rows(
            recovery_code::Entity::find()
                .filter(recovery_code::Column::AccountId.eq(account.get())),
        )
        .delete(db)
        .await
        .map_err(database)?;
        recovery_code::Entity::insert_many(hashes.into_iter().map(|hash| {
            recovery_code::ActiveModel {
                account_id: Set(account.get()),
                code_hash: Set(hash.into_string()),
                used_at: Set(None),
                created_at: Set(now.at),
                ..Default::default()
            }
        }))
        .exec(db)
        .await
        .map_err(database)?;
        legacy.delete_all(txn, account).await?;
        Ok(codes)
    }

    /// Consumes one of the account's recovery codes. One attempt of `budget` is taken first.
    /// Whitespace and `-` in the input are ignored and letters are uppercased; anything else
    /// than [`RECOVERY_CODE_CHARS`](crate::mfa::RECOVERY_CODE_CHARS) base32 characters is rejected
    /// without a query against Forge's table. A code is accepted at most once, even concurrently,
    /// and never for another account.
    ///
    /// With feature `legacy-recovery-codes` and a product hook installed
    /// (`MfaStore::with_legacy_recovery_codes`), a code that matches none of Forge's is given to
    /// the hook, which verifies and consumes it in the same transaction; Forge still decides the
    /// sign-in.
    ///
    /// # Errors
    ///
    /// [`MfaStoreError::Budget`], [`MfaStoreError::Clock`], [`MfaStoreError::Database`] and, with
    /// the hook, the product's error (`MfaStoreError::LegacyRecoveryCodes`).
    pub(crate) fn use_recovery_code_in(
        &self,
        txn: &AuthTxn<'_, Mfa>,
        budget: &SecondFactorBudget,
        input: &str,
    ) -> impl Future<Output = Result<SecondFactorOutcome>> {
        Self::use_recovery_code_row(txn, &self.clock, &self.legacy, budget, input)
    }

    /// [`Self::use_recovery_code_in`] with the store's clock as a [`TxnClock`]: it reads only
    /// after the code row's lock, with its witness (#852).
    pub(in crate::mfa) async fn use_recovery_code_row(
        txn: &AuthTxn<'_, Mfa>,
        clock: &TxnClock,
        legacy: &LegacyHook,
        budget: &SecondFactorBudget,
        input: &str,
    ) -> Result<SecondFactorOutcome> {
        let account_id = txn.account().get();
        let checked = async {
            let account = txn.account();
            if let Some(limited) = admit(budget, account).await? {
                return Ok(limited);
            }
            let db = &txn.transaction();
            // The `Mfa` stage's lock first, then the code's own row: the reading follows both.
            let (LockedOne::Found(_) | LockedOne::Absent) = lock_factor(db, account).await?;
            if let Some(hash) = RecoveryCodeHash::from_input(input) {
                let unused = Condition::all()
                    .add(recovery_code::Column::AccountId.eq(account.get()))
                    .add(recovery_code::Column::CodeHash.eq(hash.as_str()))
                    .add(recovery_code::Column::UsedAt.is_null());
                if let LockedOne::Found(code) = recovery_code::Entity::find()
                    .filter(unused)
                    .one_for_update(db)
                    .await
                    .map_err(database)?
                {
                    let now = Now::read(clock, &code)?;
                    return Ok(outcome(mark_used(db, code.id, now.at).await?));
                }
            }
            // Forge's own codes first: the product's legacy codes are asked only when none of
            // Forge's matched.
            Ok(if legacy.consume(txn, account, input).await? {
                SecondFactorOutcome::Accepted
            } else {
                SecondFactorOutcome::Rejected
            })
        }
        .await;
        logged_outcome("use_recovery_code", account_id, checked)
    }
}

/// Marks the recovery code `id`, its full primary key, used at `at`, and returns how many rows it
/// wrote (0 or 1). #543's one-row exemption: the caller runs it on the row it just locked, after
/// the factor row's lock.
async fn mark_used(db: &impl InTransaction, id: i64, at: DateTime<Utc>) -> Result<u64> {
    #[expect(
        clippy::disallowed_methods,
        reason = "#543 one-row exemption: one recovery code by its full primary key, under the row lock `use_recovery_code_in` took after the factor row's lock"
    )]
    let update = recovery_code::Entity::update_many();
    let updated = update
        .col_expr(recovery_code::Column::UsedAt, Expr::value(Some(at)))
        .filter(recovery_code::Column::Id.eq(id))
        .exec(db)
        .await
        .map_err(database)?;
    Ok(updated.rows_affected)
}
