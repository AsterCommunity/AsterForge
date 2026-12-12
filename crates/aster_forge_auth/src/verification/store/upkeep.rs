//! Removals: revocation and an account's deletion (the bounded cleanup of expired tokens is
//! in `expiry`).

use aster_forge_db::lock::{KeyOrdered, LockedOne};
use sea_orm::{ColumnTrait as _, EntityTrait as _, QueryFilter as _};

use super::super::error::{Result, VerificationStoreError};
use super::super::subject::{VerificationPurpose, VerificationSubject};
use super::{
    VerificationTokenStore, check_holder, database, delete_locked, live, lock_existing, token,
};
use crate::AuthTxn;
use crate::stage::{Holder, Token};

impl VerificationTokenStore {
    /// Revokes the token of `purpose` and `subject` (a cancelled email change, say): its row is
    /// removed. Returns whether a live token was revoked.
    ///
    /// # Errors
    ///
    /// [`VerificationStoreError::AccountNotHeld`](crate::verification::VerificationStoreError::AccountNotHeld) for an account subject the transaction does
    /// not hold; [`VerificationStoreError::Clock`](crate::verification::VerificationStoreError::Clock) and [`VerificationStoreError::Database`](crate::verification::VerificationStoreError::Database).
    pub(crate) async fn revoke_in<H: Holder>(
        &self,
        txn: &AuthTxn<'_, Token, H>,
        purpose: &VerificationPurpose,
        subject: &VerificationSubject,
    ) -> Result<bool> {
        check_holder(txn, subject)?;
        let db = &txn.transaction();
        let LockedOne::Found(row) = lock_existing(db, purpose, subject).await? else {
            return Ok(false);
        };
        let now = self
            .clock
            .now(&row)
            .map_err(VerificationStoreError::Clock)?;
        let row = row.into_row();
        delete_locked(subject, purpose)
            .exec(db)
            .await
            .map_err(database)?;
        Ok(live(&row, now))
    }

    /// Deletes every token of the account the transaction holds, of every purpose, live or not,
    /// for the product's account deletion, in its transaction (there is no foreign key across
    /// domains). Returns how many it deleted. Delete the account's cooldowns too
    /// ([`CooldownStore::delete_account_in`](crate::verification::CooldownStore::delete_account_in)).
    ///
    /// # Errors
    ///
    /// [`VerificationStoreError::Database`](crate::verification::VerificationStoreError::Database); return it from the callback.
    pub(crate) async fn delete_account_in(&self, txn: &AuthTxn<'_, Token>) -> Result<u64> {
        // The subject is the key's first column: the account's tokens, deleted one full key at a
        // time in key order (#543).
        KeyOrdered::rows(
            token::Entity::find().filter(
                token::Column::Subject.eq(VerificationSubject::encoded_account(txn.account())),
            ),
        )
        .delete(&txn.transaction())
        .await
        .map_err(database)
    }
}
