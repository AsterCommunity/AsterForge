//! Retention: the audit log's cleanup, which the domain's upkeep runs (`AuditLogStore::upkeep`,
//! feature `tasks`; #706). Exported only with `test-support`, for tests that pass their own
//! budget.

use std::future::Future;
use std::num::NonZeroU32;
use std::time::Duration;

use aster_forge_db::clock::WaitBound;
use aster_forge_db::lock::KeyOrdered;
use aster_forge_db::transaction;
use chrono::{DateTime, Utc};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder, QuerySelect};

use super::entity::{Column, Entity};
use super::{AuditLogStore, AuditLogStoreError, Result, database};

/// Rows one batch of [`AuditLogRetention::delete_expired`] deletes at most, so one batch of keys
/// is in memory at a time.
const AUDIT_DELETE_BATCH: u32 = 256;

/// The audit log's retention cleanup.
pub trait AuditLogRetention {
    /// Deletes up to `limit` of the rows older than `retention` by the store's clock (created
    /// before its reading minus `retention`), oldest first, and returns how many it deleted.
    /// `limit` is one maintenance tick's budget: a product calls this once per tick, and a backlog
    /// larger than the budget is caught up over the following ticks.
    ///
    /// The rows go in batches of at most 256, one transaction each, through
    /// [`KeyOrdered`] (#543): a batch reads the primary keys of its oldest expired rows, then
    /// deletes them one primary key at a time in key order, skipping a row another transaction
    /// holds (`SKIP LOCKED`, left for the next tick). The call ends when a batch reads fewer rows
    /// than it asked for (none left), when a batch deletes nothing (another cleanup holds it), or
    /// when the budget is spent. So it never reads more than one batch of keys into memory, never
    /// waits for a product transaction on `PostgreSQL` or `MySQL`, and never locks a range. On
    /// `SQLite` each batch's transaction begins with `BEGIN IMMEDIATE`, so it waits for the writer
    /// lock like any other write, and nothing is ever skipped. The reading is taken once, before
    /// the first batch. A retention reaching back before the Unix epoch,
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
        let Some(cutoff) = retention_cutoff(now, retention) else {
            return Ok(0);
        };
        let mut deleted = 0_u64;
        let mut left = limit.get();
        while left > 0 {
            let batch = left.min(AUDIT_DELETE_BATCH);
            let (read, removed) =
                transaction::with_transaction(&self.db, async |txn| -> Result<(u32, u64)> {
                    let ids: Vec<i64> = Entity::find()
                        .select_only()
                        .column(Column::Id)
                        .filter(Column::CreatedAt.lt(cutoff))
                        .order_by_asc(Column::CreatedAt)
                        .order_by_asc(Column::Id)
                        .limit(u64::from(batch))
                        .into_tuple()
                        .all(txn)
                        .await
                        .map_err(database)?;
                    if ids.is_empty() {
                        return Ok((0, 0));
                    }
                    let read = u32::try_from(ids.len()).unwrap_or(batch);
                    let removed = KeyOrdered::rows(Entity::find().filter(Column::Id.is_in(ids)))
                        .skip_locked()
                        .delete(txn)
                        .await
                        .map_err(database)?;
                    Ok((read, removed))
                })
                .await?;
            deleted = deleted.saturating_add(removed);
            // A short read: no expired row is left. A batch that deleted nothing is held whole by
            // another transaction (an overlapping cleanup deleting the same rows): reading it again
            // would only spend the budget.
            if read < batch || removed == 0 {
                break;
            }
            left = left.saturating_sub(read);
        }
        Ok(deleted)
    }
}

/// `now - retention`, or `None` when that is before the Unix epoch (or outside `chrono`'s range):
/// every stored time is at or after the epoch, so nothing is older.
pub(super) fn retention_cutoff(now: DateTime<Utc>, retention: Duration) -> Option<DateTime<Utc>> {
    chrono::Duration::from_std(retention)
        .ok()
        .and_then(|retention| now.checked_sub_signed(retention))
        .filter(|cutoff| *cutoff > DateTime::UNIX_EPOCH)
}

#[cfg(test)]
mod tests;
