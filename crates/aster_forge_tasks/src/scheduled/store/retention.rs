//! The scheduled task events' retention: what the tasks domain's upkeep deletes (#706).

use std::num::NonZeroU32;
use std::time::Duration;

use aster_forge_db::clock::WaitBound;
use aster_forge_db::retention::{cutoff, delete_in_batches};
use aster_forge_utils::reverse_dns::ReverseDns;
use sea_orm::{ColumnTrait as _, Condition};

use super::entity::event::{Column, Entity};
use super::{Result, ScheduledTaskDbStore, ScheduledTaskStoreError};

/// The scheduled task events of one leased group: its namespace and its catalog store, from
/// [`ScheduledRuntimeTaskGroup::events`](crate::ScheduledRuntimeTaskGroup::events). The tasks
/// domain's upkeep (`TaskQueue::upkeep`) purges them, so the events it deletes are always the
/// namespace the scheduler writes them under, whatever the queue's own namespace.
#[derive(Clone, Debug)]
pub struct ScheduledEvents {
    pub(crate) namespace: ReverseDns,
    pub(crate) store: ScheduledTaskDbStore,
}

impl ScheduledEvents {
    /// Deletes up to `limit` of these events that finished more than `retention` ago
    /// ([`ScheduledTaskDbStore::purge_events`]).
    pub(crate) async fn purge(&self, retention: Duration, limit: NonZeroU32) -> Result<u64> {
        self.store
            .purge_events(&self.namespace, retention, limit)
            .await
    }
}

impl ScheduledTaskDbStore {
    /// The events of `namespace`, as a group of that namespace hands them to the upkeep, for
    /// tests that run the upkeep without a leased group.
    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn events_for(&self, namespace: ReverseDns) -> ScheduledEvents {
        ScheduledEvents {
            namespace,
            store: self.clone(),
        }
    }

    /// Deletes up to `limit` events of `namespace`'s scheduled tasks that finished more than
    /// `retention` ago by the store's clock, oldest first, and returns how many it deleted.
    ///
    /// The events go through [`delete_in_batches`]: at most 256 per transaction, skipping one
    /// another transaction holds. A retention reaching back before the Unix epoch ([`cutoff`])
    /// sends no query.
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
        let expired = || {
            Condition::all()
                .add(Column::Namespace.eq(namespace.as_str()))
                .add(Column::FinishedAt.lt(cutoff))
        };
        delete_in_batches::<Entity>(
            &self.db,
            Column::Id,
            &[Column::FinishedAt, Column::Id],
            expired,
            limit,
        )
        .await
        .map_err(ScheduledTaskStoreError::from)
    }
}
