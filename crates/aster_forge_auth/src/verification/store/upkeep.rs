//! Reads and removals: the pending token for a "code sent" page, revocation, an account's
//! deletion and the bounded cleanup of expired tokens.

#[cfg(any(feature = "flows", feature = "test-support"))]
use std::num::NonZeroU32;

use aster_forge_db::clock::WaitBound;
use aster_forge_db::lock::LockedOne;
use sea_orm::{
    ColumnTrait as _, Condition, EntityTrait as _, QueryFilter as _, QueryOrder as _,
    QuerySelect as _,
};

#[cfg(any(feature = "flows", feature = "test-support"))]
use super::super::cleanup::delete_fenced;
use super::super::error::Result;
#[cfg(any(feature = "flows", feature = "test-support"))]
use super::super::error::VerificationStoreError;
#[cfg(any(feature = "flows", feature = "test-support"))]
use super::super::expiry::ExpiredRows;
use super::super::secret::IssueId;
use super::super::subject::{VerificationPurpose, VerificationSubject, VerificationTarget};
use super::{
    CODE, PendingVerification, VerificationKind, VerificationTokenStore, check_holder, clock_error,
    database, key, live, lock_existing, token,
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
            .map_err(clock_error)?;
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
        let now = self.clock.now(&row).map_err(clock_error)?;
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

#[cfg(any(feature = "flows", feature = "test-support"))]
impl ExpiredRows for VerificationTokenStore {
    type Error = VerificationStoreError;

    /// Deletes up to `limit` tokens that expired by now, oldest first, in batches of at most 256
    /// rows each committed on its own, and returns how many it deleted. A token re-issued between
    /// the select and the delete is not deleted: the delete matches each row's selected issue id,
    /// so a re-issue counts even when the re-issuing instance's clock lags this one's by more
    /// than the lifetime. The table holds at most one row per purpose and subject, and
    /// expired rows stay until this removes them; run it periodically.
    ///
    /// # Errors
    ///
    /// [`VerificationStoreError::Clock`](crate::verification::VerificationStoreError::Clock) and [`VerificationStoreError::Database`](crate::verification::VerificationStoreError::Database); batches
    /// deleted before an error stay deleted.
    async fn delete_expired(&self, limit: NonZeroU32) -> Result<u64> {
        let now = self
            .clock
            .now_unlocked(WaitBound::RowLocksOf(
                "a token step that locked a token before it expired",
            ))
            .map_err(clock_error)?;
        let deleted = delete_fenced::<token::Entity, (String, String, String)>(
            &self.db,
            limit,
            || {
                token::Entity::find()
                    .select_only()
                    .column(token::Column::Subject)
                    .column(token::Column::Purpose)
                    .column(token::Column::IssueId)
                    .filter(token::Column::ExpiresAt.lte(now))
                    .order_by_asc(token::Column::ExpiresAt)
            },
            // Every issue has a new id, so the selected one is gone after a re-issue (whatever the
            // re-issuing clock read).
            |(subject, purpose, issue_id)| {
                Condition::all()
                    .add(token::Column::Subject.eq(subject.as_str()))
                    .add(token::Column::Purpose.eq(purpose.as_str()))
                    .add(token::Column::IssueId.eq(issue_id.as_str()))
            },
        )
        .await
        .map_err(database)?;
        aster_forge_logging::debug!(
            table = "aster_forge_auth_verification_tokens",
            deleted,
            limit = limit.get(),
            "expired verification rows deleted"
        );
        Ok(deleted)
    }
}
