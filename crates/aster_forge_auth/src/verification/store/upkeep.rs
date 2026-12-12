//! Reads and removals: the pending token for a "code sent" page, revocation, an account's
//! deletion (the bounded cleanup of expired tokens is in `expiry`).

use aster_forge_db::clock::WaitBound;
use aster_forge_db::lock::LockedOne;
use sea_orm::{ColumnTrait as _, EntityTrait as _, QueryFilter as _};

use super::super::error::{Result, VerificationStoreError};
use super::super::secret::IssueId;
use super::super::subject::{VerificationPurpose, VerificationSubject, VerificationTarget};
use super::{
    CODE, PendingVerification, VerificationKind, VerificationTokenStore, check_holder, database,
    key, live, lock_existing, token,
};
use crate::AuthTxn;
use crate::stage::{Holder, Token};

impl VerificationTokenStore {
    /// The live token of `purpose` and `subject`, without its secret, read outside any
    /// transaction; `None` when there is none, or it expired, was used or exhausted.
    ///
    /// # Errors
    ///
    /// [`VerificationStoreError::Clock`](crate::verification::VerificationStoreError::Clock) and [`VerificationStoreError::Database`](crate::verification::VerificationStoreError::Database).
    pub async fn find_pending(
        &self,
        purpose: &VerificationPurpose,
        subject: &VerificationSubject,
    ) -> Result<Option<PendingVerification>> {
        let row = token::Entity::find()
            .filter(key(subject, purpose))
            .one(&self.db)
            .await
            .map_err(database)?;
        let now = self
            .clock
            .now_unlocked(WaitBound::NoLock)
            .map_err(VerificationStoreError::Clock)?;
        Ok(row
            .filter(|row| live(row, now))
            .map(|row| PendingVerification {
                kind: if row.kind == CODE {
                    VerificationKind::Code
                } else {
                    VerificationKind::Link
                },
                target: VerificationTarget::stored(row.target, row.binding),
                issue_id: IssueId::stored(row.issue_id),
                issued_at: row.issued_at,
                expires_at: row.expires_at,
                attempts_left: u8::try_from(row.attempts_left).unwrap_or(0),
            }))
    }

    /// Revokes the token of `purpose` and `subject` (a cancelled email change, say): its row is
    /// removed. Returns whether a live token was revoked.
    ///
    /// # Errors
    ///
    /// [`VerificationStoreError::AccountNotHeld`](crate::verification::VerificationStoreError::AccountNotHeld) for an account subject the transaction does
    /// not hold; [`VerificationStoreError::Clock`](crate::verification::VerificationStoreError::Clock) and [`VerificationStoreError::Database`](crate::verification::VerificationStoreError::Database).
    pub async fn revoke_in<H: Holder>(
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
        #[expect(
            clippy::disallowed_methods,
            reason = "pending #543 PR2: an auth store write to convert to KeyOrdered or a one-row helper"
        )]
        token::Entity::delete_many()
            .filter(key(subject, purpose))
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
    pub async fn delete_account_in(&self, txn: &AuthTxn<'_, Token>) -> Result<u64> {
        #[expect(
            clippy::disallowed_methods,
            reason = "pending #543 PR2: an auth store write to convert to KeyOrdered or a one-row helper"
        )]
        let removed = token::Entity::delete_many()
            .filter(token::Column::Subject.eq(VerificationSubject::encoded_account(txn.account())))
            .exec(&txn.transaction())
            .await
            .map_err(database)?;
        Ok(removed.rows_affected)
    }
}
