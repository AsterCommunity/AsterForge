//! Reads (one task, a page of tasks) and retention.

#![cfg_attr(
    not(all(test, feature = "migrations")),
    expect(
        dead_code,
        reason = "the queue handle (#695 PR 2) is the store's caller; until then only the tests are"
    )
)]

use std::time::Duration;

use aster_forge_db::clock::WaitBound;
use aster_forge_db::lock::{LockedOne, LockingSelect as _};
use aster_forge_db::transaction::with_transaction;
use aster_forge_utils::reverse_dns::ReverseDns;
use chrono::{DateTime, TimeDelta, Utc};
use sea_orm::{
    ColumnTrait as _, EntityTrait as _, QueryFilter as _, QueryOrder as _, QuerySelect as _,
};

use super::apply::{Applied, TaskChange, transition};
use super::entity::task::{Column, Entity};
use super::row::{StoredTask, status_str};
use super::{Result, TaskStore, TaskStoreError, database};
use crate::TaskLifecycleState;

/// Which tasks a listing returns.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct TaskListFilter<'a> {
    /// Only this kind.
    pub(crate) kind: Option<&'a str>,
    /// Only this subject.
    pub(crate) subject: Option<&'a str>,
    /// Only these statuses (all when empty).
    pub(crate) statuses: &'a [TaskLifecycleState],
}

impl TaskStore {
    /// The task `id` of `namespace`, as stored now.
    ///
    /// # Errors
    ///
    /// [`TaskStoreError::CorruptRow`] for a row that does not decode, and
    /// [`TaskStoreError::Database`].
    pub(crate) async fn find(&self, namespace: &ReverseDns, id: i64) -> Result<Option<StoredTask>> {
        Entity::find_by_id(id)
            .filter(Column::Namespace.eq(namespace.as_str()))
            .one(&self.db)
            .await
            .map_err(database)?
            .map(StoredTask::decode)
            .transpose()
    }

    /// Up to `limit` tasks of `namespace` matching `filter`, newest first, with ids below
    /// `before` when it is set (the previous page's last id).
    ///
    /// # Errors
    ///
    /// As [`Self::find`].
    pub(crate) async fn list(
        &self,
        namespace: &ReverseDns,
        filter: &TaskListFilter<'_>,
        before: Option<i64>,
        limit: u64,
    ) -> Result<Vec<StoredTask>> {
        let mut query = Entity::find().filter(Column::Namespace.eq(namespace.as_str()));
        if let Some(kind) = filter.kind {
            query = query.filter(Column::Kind.eq(kind));
        }
        if let Some(subject) = filter.subject {
            query = query.filter(Column::Subject.eq(subject));
        }
        if !filter.statuses.is_empty() {
            query =
                query.filter(Column::Status.is_in(filter.statuses.iter().copied().map(status_str)));
        }
        if let Some(before) = before {
            query = query.filter(Column::Id.lt(before));
        }
        query
            .order_by_desc(Column::Id)
            .limit(limit)
            .all(&self.db)
            .await
            .map_err(database)?
            .into_iter()
            .map(StoredTask::decode)
            .collect()
    }

    /// Deletes up to `limit` tasks of `namespace` that finished more than `retention` ago,
    /// oldest first: each through the executor's `Purge`, under its row lock taken with
    /// `SKIP LOCKED` (a task another transaction holds waits for the next run). Returns how many
    /// were deleted. Product rows referencing a task (`ON DELETE CASCADE`) go with it.
    ///
    /// The clock is read before the statements, which never wait for a lock.
    ///
    /// # Errors
    ///
    /// [`TaskStoreError::Clock`] and [`TaskStoreError::Database`]; nothing is deleted then.
    pub(crate) async fn purge_finished(
        &self,
        namespace: &ReverseDns,
        retention: Duration,
        limit: u64,
    ) -> Result<u64> {
        let now = self
            .clock
            .now_unlocked(WaitBound::NoLock)
            .map_err(TaskStoreError::Clock)?;
        let finished_before = TimeDelta::from_std(retention)
            .ok()
            .and_then(|retention| now.checked_sub_signed(retention))
            .unwrap_or(DateTime::<Utc>::MIN_UTC);
        let terminal = [
            TaskLifecycleState::Succeeded,
            TaskLifecycleState::Failed,
            TaskLifecycleState::Canceled,
        ]
        .map(status_str);
        with_transaction(&self.db, async |txn| {
            let candidates: Vec<i64> = Entity::find()
                .select_only()
                .column(Column::Id)
                .filter(Column::Namespace.eq(namespace.as_str()))
                .filter(Column::Status.is_in(terminal))
                .filter(Column::FinishedAt.lt(finished_before))
                .order_by_asc(Column::FinishedAt)
                .order_by_asc(Column::Id)
                .limit(limit)
                .into_tuple()
                .all(txn)
                .await
                .map_err(database)?;
            let mut purged: u64 = 0;
            for id in candidates {
                let LockedOne::Found(row) = Entity::find_by_id(id)
                    .one_for_update_skip_locked(txn)
                    .await
                    .map_err(database)?
                else {
                    continue;
                };
                let task = match StoredTask::decode(row.into_row()) {
                    Ok(task) => task,
                    Err(error) => {
                        aster_forge_logging::warn!(
                            task_id = id,
                            error = &error as &dyn std::error::Error,
                            "a task that does not decode was set aside by the purge"
                        );
                        continue;
                    }
                };
                let change = TaskChange::Purge { finished_before };
                if transition(txn, task, &change, now, &self.instance).await? == Applied::Purged {
                    purged = purged.saturating_add(1);
                }
            }
            Ok(purged)
        })
        .await
    }
}
