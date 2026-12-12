//! Recovery codes in the MFA store: replacing the account's set, and using one code once.

use aster_forge_db::lock::{LockedOne, LockingSelect as _};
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
    MfaStore, Now, Result, SecondFactorOutcome, admit, ensure_factor, lock_factor, logged_outcome,
    outcome,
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
    /// # Errors
    ///
    /// [`MfaStoreError::Clock`] and
    /// [`MfaStoreError::Database`].
    pub async fn replace_recovery_codes_in<'t, S: Precedes<Mfa>>(
        &self,
        held: Held<'t, S>,
        count: RecoveryCodeCount,
    ) -> Result<(Held<'t, Mfa>, RecoveryCodes)> {
        let held = held.advance::<Mfa>();
        let txn = held.auth();
        let account = txn.account();
        let db = &txn.transaction();
        let factor = ensure_factor(db, account).await?;
        let now = Now::read(&self.clock, &factor)?;
        let (codes, hashes) = RecoveryCodes::generate(count);
        #[expect(
            clippy::disallowed_methods,
            reason = "pending #543 PR2: an auth store write to convert to KeyOrdered or a one-row helper"
        )]
        recovery_code::Entity::delete_many()
            .filter(recovery_code::Column::AccountId.eq(account.get()))
            .exec(db)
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
        Ok((held, codes))
    }

    /// Consumes one of the account's recovery codes. One attempt of `budget` is taken first.
    /// Whitespace and `-` in the input are ignored and letters are uppercased; anything else
    /// than [`RECOVERY_CODE_CHARS`](crate::mfa::RECOVERY_CODE_CHARS) base32 characters is rejected
    /// without a query. A code is accepted at most once, even concurrently, and never for another
    /// account.
    ///
    /// # Errors
    ///
    /// [`MfaStoreError::Budget`],
    /// [`MfaStoreError::Clock`] and
    /// [`MfaStoreError::Database`].
    pub(crate) async fn use_recovery_code_in(
        &self,
        txn: &AuthTxn<'_, Mfa>,
        budget: &SecondFactorBudget,
        input: &str,
    ) -> Result<SecondFactorOutcome> {
        let account_id = txn.account().get();
        let checked = async {
            let account = txn.account();
            if let Some(limited) = admit(budget, account).await? {
                return Ok(limited);
            }
            let Some(hash) = RecoveryCodeHash::from_input(input) else {
                return Ok(SecondFactorOutcome::Rejected);
            };
            let db = &txn.transaction();
            // The `Mfa` stage's lock first, then the code's own row: the reading follows both.
            let _ = lock_factor(db, account).await?;
            let unused = Condition::all()
                .add(recovery_code::Column::AccountId.eq(account.get()))
                .add(recovery_code::Column::CodeHash.eq(hash.as_str()))
                .add(recovery_code::Column::UsedAt.is_null());
            let LockedOne::Found(code) = recovery_code::Entity::find()
                .filter(unused.clone())
                .one_for_update(db)
                .await
                .map_err(database)?
            else {
                return Ok(SecondFactorOutcome::Rejected);
            };
            let now = Now::read(&self.clock, &code)?;
            #[expect(
                clippy::disallowed_methods,
                reason = "pending #543 PR2: an auth store write to convert to KeyOrdered or a one-row helper"
            )]
            let updated = recovery_code::Entity::update_many()
                .col_expr(recovery_code::Column::UsedAt, Expr::value(Some(now.at)))
                .filter(unused)
                .exec(db)
                .await
                .map_err(database)?;
            Ok(outcome(updated.rows_affected))
        }
        .await;
        logged_outcome("use_recovery_code", account_id, checked)
    }
}
