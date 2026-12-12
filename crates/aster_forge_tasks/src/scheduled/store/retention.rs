//! The scheduled task events' retention: what the tasks domain's upkeep deletes (#706).

use std::num::NonZeroU32;
use std::time::Duration;

use aster_forge_db::DbError;
use aster_forge_db::clock::WaitBound;
use aster_forge_db::lock::KeyOrdered;
use aster_forge_db::transaction::with_transaction;
use aster_forge_utils::reverse_dns::ReverseDns;
use chrono::{DateTime, Utc};
use sea_orm::{
    ColumnTrait as _, EntityTrait as _, QueryFilter as _, QueryOrder as _, QuerySelect as _,
};

use super::entity::event::{Column, Entity};
use super::{Result, ScheduledTaskDbStore, ScheduledTaskStoreError};

/// How many events one transaction deletes at most.
const EVENT_DELETE_BATCH: u32 = 256;

impl ScheduledTaskDbStore {
    /// Deletes up to `limit` events of `namespace`'s scheduled tasks that finished more than
    /// `retention` ago by the store's clock, oldest first, and returns how many it deleted.
    ///
    /// The events go in batches of at most 256, one transaction each, through [`KeyOrdered`]
    /// (#543): a batch reads the ids of its oldest expired events, then deletes them one id at a
    /// time in key order, skipping one another transaction holds. The call ends when a batch reads
    /// fewer events than it asked for (none left), deletes nothing, or the budget is spent. Events
    /// are append-only, so no event changes between the read and its delete. A retention reaching
    /// back before the Unix epoch deletes nothing.
    ///
    /// # Errors
    ///
    /// [`ScheduledTaskStoreError::Clock`] (nothing deleted) and
    /// [`ScheduledTaskStoreError::Database`]; batches deleted before it stay deleted.
    pub(crate) async fn purge_events(
        &self,
        namespace: &ReverseDns,
        retention: Duration,
        limit: NonZeroU32,
    ) -> Result<u64> {
        let now = self
            .clock
            .now_unlocked(WaitBound::NoLock)
            .map_err(ScheduledTaskStoreError::Clock)?;
        let Some(cutoff) = cutoff(now, retention) else {
            return Ok(0);
        };
        let mut deleted = 0_u64;
        let mut left = limit.get();
        while left > 0 {
            let batch = left.min(EVENT_DELETE_BATCH);
            let (read, removed) = with_transaction(&self.db, async |txn| -> Result<(u32, u64)> {
                let ids: Vec<i64> = Entity::find()
                    .select_only()
                    .column(Column::Id)
                    .filter(Column::Namespace.eq(namespace.as_str()))
                    .filter(Column::FinishedAt.lt(cutoff))
                    .order_by_asc(Column::FinishedAt)
                    .order_by_asc(Column::Id)
                    .limit(u64::from(batch))
                    .into_tuple()
                    .all(txn)
                    .await
                    .map_err(DbError::from)?;
                if ids.is_empty() {
                    return Ok((0, 0));
                }
                let read = u32::try_from(ids.len()).unwrap_or(batch);
                let removed = KeyOrdered::rows(Entity::find().filter(Column::Id.is_in(ids)))
                    .skip_locked()
                    .delete(txn)
                    .await
                    .map_err(DbError::from)?;
                Ok((read, removed))
            })
            .await?;
            deleted = deleted.saturating_add(removed);
            // A short read: no expired event is left. A batch that deleted nothing is held by
            // another purge: reading it again would only spend the budget.
            if read < batch || removed == 0 {
                break;
            }
            left = left.saturating_sub(read);
        }
        Ok(deleted)
    }
}

/// `now - retention`, or `None` when that is before the Unix epoch, where no event is dated.
fn cutoff(now: DateTime<Utc>, retention: Duration) -> Option<DateTime<Utc>> {
    chrono::Duration::from_std(retention)
        .ok()
        .and_then(|retention| now.checked_sub_signed(retention))
        .filter(|cutoff| *cutoff > DateTime::UNIX_EPOCH)
}
