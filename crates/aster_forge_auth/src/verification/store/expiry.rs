//! The bounded cleanup of expired tokens, which the account flows' upkeep runs.

use std::num::NonZeroU32;

use aster_forge_db::clock::WaitBound;
use sea_orm::{
    ColumnTrait as _, Condition, EntityTrait as _, QueryFilter as _, QueryOrder as _,
    QuerySelect as _,
};

use super::super::cleanup::delete_fenced;
use super::super::error::{Result, VerificationStoreError};
use super::super::expiry::ExpiredRows;
use super::{VerificationTokenStore, database, token};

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
            .map_err(VerificationStoreError::Clock)?;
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
