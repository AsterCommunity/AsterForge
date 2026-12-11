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

use super::apply::{Applied, write_transition};
use super::entity::task::{Column, Entity};
use super::row::{StoredTask, status_str};
use super::{Result, TaskStore, TaskStoreError, database};
use crate::{TaskEvent, TaskLifecycleState};

/// A page of tasks ([`TaskStore::list`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct TaskListing {
    /// The tasks, newest first.
    pub(crate) tasks: Vec<StoredTask>,
    /// The tasks of the page that do not decode (written outside the store), newest first.
    pub(crate) set_aside: Vec<SetAsideTask>,
    /// The `before` of the next page: the last id read, when the page was full.
    pub(crate) next_before: Option<i64>,
}

/// A task a listing passed over because a column holds a value no Forge version writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SetAsideTask {
    /// The task.
    pub(crate) id: i64,
    /// The column.
    pub(crate) column: &'static str,
}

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
    /// `before` when it is set ([`TaskListing::next_before`] of the previous page). A task that
    /// does not decode is not in [`TaskListing::tasks`]: it is reported in
    /// [`TaskListing::set_aside`] (and logged at WARN the first time), and the page goes on.
    ///
    /// # Errors
    ///
    /// [`TaskStoreError::Database`].
    pub(crate) async fn list(
        &self,
        namespace: &ReverseDns,
        filter: &TaskListFilter<'_>,
        before: Option<i64>,
        limit: u64,
    ) -> Result<TaskListing> {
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
        let rows = query
            .order_by_desc(Column::Id)
            .limit(limit)
            .all(&self.db)
            .await
            .map_err(database)?;
        let full = u64::try_from(rows.len()).is_ok_and(|read| read == limit);
        let mut listing = TaskListing {
            next_before: rows.last().map(|row| row.id).filter(|_| full),
            ..TaskListing::default()
        };
        for row in rows {
            let id = row.id;
            match StoredTask::decode(row) {
                Ok(task) => {
                    self.readmit(id);
                    listing.tasks.push(task);
                }
                Err(error) => {
                    self.set_aside(id, &error);
                    if let TaskStoreError::CorruptRow { id, column } = error {
                        listing.set_aside.push(SetAsideTask { id, column });
                    }
                }
            }
        }
        Ok(listing)
    }

    /// Deletes up to `limit` tasks of `namespace` that finished more than `retention` ago,
    /// oldest first: each through the executor's `Purge`, under its row lock taken with
    /// `SKIP LOCKED` (a task another transaction holds waits for the next run). Returns how many
    /// were deleted. Product rows referencing a task (`ON DELETE CASCADE`) go with it.
    ///
    /// The clock is read before the transaction, which may wait for another writer at its
    /// `BEGIN` (`SQLite`'s writer lock); every row lock after it is taken with `SKIP LOCKED`. A
    /// reading older by that wait only makes the purge delete less.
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
            .now_unlocked(WaitBound::RowLocksOf(
                "another task write transaction, at BEGIN on SQLite",
            ))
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
                        self.set_aside(id, &error);
                        continue;
                    }
                };
                let purge = TaskEvent::Purge { finished_before };
                let applied = write_transition(txn, task, &purge, now, |_| Vec::new()).await?;
                if applied == Applied::Purged {
                    purged = purged.saturating_add(1);
                }
            }
            Ok(purged)
        })
        .await
    }
}
