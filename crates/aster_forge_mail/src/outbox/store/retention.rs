//! Retention: the mail outbox's cleanup, which the domain's upkeep runs
//! (`MailOutboxStore::upkeep`, feature `runtime-component`; #706). Exported only with
//! `test-support`, for tests that pass their own budget.

use std::future::Future;
use std::num::NonZeroU32;
use std::time::Duration;

use aster_forge_db::clock::WaitBound;
use aster_forge_db::retention::{cutoff, delete_in_batches};
use sea_orm::{ColumnTrait, Condition, Iterable as _};

use super::entity::{Column, Entity};
use super::{MailOutboxStore, MailOutboxStoreError, Result};
use crate::MailOutboxStatus;

/// The mail outbox's retention cleanup.
pub trait MailOutboxRetention {
    /// Deletes up to `limit` of the finished rows (sent, failed or superseded) that finished
    /// more than `retention` ago by the store's clock (`updated_at`, which the final mark sets,
    /// before its reading minus `retention`), lowest id first, and returns how many it deleted.
    /// `limit` is one upkeep run's budget; a backlog larger than it is caught up over the
    /// following runs. A pending, retry or processing row is never deleted, however
    /// old.
    ///
    /// The rows go through `aster_forge_db::retention::delete_in_batches`: at most 256 per
    /// transaction, skipping a row another transaction holds (left for the next run) and
    /// deleting only a row still finished and past the cutoff under its lock, never waiting for a
    /// product transaction on `PostgreSQL` or `MySQL` and never locking a range. The reading is
    /// taken once, before the first batch. A retention reaching back before the Unix epoch sends
    /// no query.
    ///
    /// # Errors
    ///
    /// [`MailOutboxStoreError::Clock`] when the store's clock reads a time no backend stores
    /// (nothing deleted), and [`MailOutboxStoreError::Database`] when a statement fails; batches
    /// deleted before it stay deleted.
    fn delete_expired(
        &self,
        retention: Duration,
        limit: NonZeroU32,
    ) -> impl Future<Output = Result<u64>> + Send;
}

impl MailOutboxRetention for MailOutboxStore {
    async fn delete_expired(&self, retention: Duration, limit: NonZeroU32) -> Result<u64> {
        let now = self
            .clock
            .now_unlocked(WaitBound::NoLock)
            .map_err(MailOutboxStoreError::Clock)?;
        let Some(cutoff) = cutoff(now, retention) else {
            return Ok(0);
        };
        let finished: Vec<MailOutboxStatus> = MailOutboxStatus::iter()
            .filter(|status| status.is_terminal())
            .collect();
        delete_in_batches::<Entity>(
            &self.db,
            Column::Id,
            &[Column::Id],
            || {
                Condition::all()
                    .add(Column::Status.is_in(finished.clone()))
                    .add(Column::UpdatedAt.lt(cutoff))
            },
            limit,
        )
        .await
        .map_err(MailOutboxStoreError::Database)
    }
}
