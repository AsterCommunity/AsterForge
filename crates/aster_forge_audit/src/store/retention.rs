//! Retention: the audit log's cleanup, which the domain's upkeep runs (`AuditLogStore::upkeep`,
//! feature `tasks`; #706). Exported only with `test-support`, for tests that pass their own
//! budget.

use std::future::Future;
use std::num::NonZeroU32;
use std::time::Duration;

use aster_forge_db::clock::WaitBound;
use aster_forge_db::retention::{cutoff, delete_in_batches};
use sea_orm::{ColumnTrait, Condition};

use super::entity::{Column, Entity};
use super::{AuditLogStore, AuditLogStoreError, Result};

/// The audit log's retention cleanup.
pub trait AuditLogRetention {
    /// Deletes up to `limit` of the rows older than `retention` by the store's clock (created
    /// before its reading minus `retention`), oldest first, and returns how many it deleted.
    /// `limit` is one maintenance tick's budget: a product calls this once per tick, and a backlog
    /// larger than the budget is caught up over the following ticks.
    ///
    /// The rows go through `aster_forge_db::retention::delete_in_batches`: at most 256 per
    /// transaction, skipping a row another transaction holds (left for the next run), never
    /// waiting for a product transaction on `PostgreSQL` or `MySQL` and never locking a range.
    /// The reading is taken once, before the first batch. A retention reaching back before the Unix epoch,
    /// where no row is dated, deletes nothing and touches no row. A zero retention deletes the
    /// rows created before the reading: products that let operators disable retention skip the
    /// call.
    ///
    /// # Errors
    ///
    /// [`AuditLogStoreError::Clock`] when the store's clock reads a time no backend stores
    /// (nothing deleted), and [`AuditLogStoreError::Database`] when a statement fails; batches
    /// deleted before it stay deleted.
    fn delete_expired(
        &self,
        retention: Duration,
        limit: NonZeroU32,
    ) -> impl Future<Output = Result<u64>> + Send;
}

impl AuditLogRetention for AuditLogStore {
    async fn delete_expired(&self, retention: Duration, limit: NonZeroU32) -> Result<u64> {
        let now = self
            .clock
            .now_unlocked(WaitBound::NoLock)
            .map_err(AuditLogStoreError::Clock)?;
        let Some(cutoff) = cutoff(now, retention) else {
            return Ok(0);
        };
        delete_in_batches::<Entity>(
            &self.db,
            Column::Id,
            &[Column::CreatedAt, Column::Id],
            || Condition::all().add(Column::CreatedAt.lt(cutoff)),
            limit,
        )
        .await
        .map_err(AuditLogStoreError::Database)
    }
}
