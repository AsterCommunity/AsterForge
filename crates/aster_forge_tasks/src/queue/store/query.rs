//! Reads (one task, a page of tasks) and retention.

#![cfg_attr(
    not(all(test, feature = "migrations")),
    expect(
        dead_code,
        reason = "the queue handle (#695 PR 2) is the store's caller; until then only the tests are"
    )
)]

use std::collections::BTreeSet;
use std::time::Duration;

use aster_forge_db::clock::WaitBound;
use aster_forge_db::lock::{LockedOne, LockingSelect as _};
use aster_forge_db::transaction::{InTransaction, with_transaction};
use aster_forge_utils::reverse_dns::ReverseDns;
use chrono::{DateTime, TimeDelta, Utc};
use sea_orm::{
    ColumnTrait as _, EntityTrait as _, QueryFilter as _, QueryOrder as _, QuerySelect as _,
};

use super::apply::{Applied, write_transition};
use super::claim::MAX_PASSED_OVER;
use super::entity::task::{Column, Entity};
use super::row::SetAsideTask;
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
        let Some(row) = Entity::find_by_id(id)
            .filter(Column::Namespace.eq(namespace.as_str()))
            .one(&self.db)
            .await
            .map_err(database)?
        else {
            return Ok(None);
        };
        match StoredTask::decode(row) {
            Ok(task) => {
                self.readmit(id);
                Ok(Some(task))
            }
            Err(corrupt) => {
                self.set_aside(corrupt);
                Err(corrupt.into())
            }
        }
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
                Err(corrupt) => {
                    self.set_aside(corrupt);
                    listing.set_aside.push(corrupt);
                }
            }
        }
        Ok(listing)
    }

    /// Deletes up to `limit` tasks of `namespace` that finished more than `retention` ago,
    /// oldest first: each through the lifecycle's `Purge`, under its row lock taken with
    /// `SKIP LOCKED`. A task another transaction holds (at most 256 per run) and a task set aside
    /// because it does not decode are left, and the purge reads further tasks instead, so
    /// neither takes a place in `limit`. Returns how many were deleted. Product rows referencing
    /// a task (`ON DELETE CASCADE`) go with it. Set-aside tasks that are no longer stored are
    /// forgotten.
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
            let mut set_aside = self.set_aside_ids();
            let mut passed_over: Vec<i64> = Vec::new();
            let mut purged: u64 = 0;
            while purged < limit && passed_over.len() < MAX_PASSED_OVER {
                let candidates: Vec<i64> = Entity::find()
                    .select_only()
                    .column(Column::Id)
                    .filter(Column::Namespace.eq(namespace.as_str()))
                    .filter(Column::Status.is_in(terminal))
                    .filter(Column::FinishedAt.lt(finished_before))
                    .filter(Column::Id.is_not_in(set_aside.iter().chain(&passed_over).copied()))
                    .order_by_asc(Column::FinishedAt)
                    .order_by_asc(Column::Id)
                    .limit(limit.saturating_sub(purged))
                    .into_tuple()
                    .all(txn)
                    .await
                    .map_err(database)?;
                if candidates.is_empty() {
                    break;
                }
                for id in candidates {
                    let LockedOne::Found(row) = Entity::find_by_id(id)
                        .one_for_update_skip_locked(txn)
                        .await
                        .map_err(database)?
                    else {
                        passed_over.push(id);
                        continue;
                    };
                    let task = match StoredTask::decode(row.into_row()) {
                        Ok(task) => task,
                        Err(corrupt) => {
                            self.set_aside(corrupt);
                            set_aside.push(id);
                            continue;
                        }
                    };
                    let purge = TaskEvent::Purge { finished_before };
                    match write_transition(txn, task, &purge, now, |_| Vec::new()).await? {
                        Applied::Purged => purged = purged.saturating_add(1),
                        Applied::Written { .. } | Applied::Refused { .. } | Applied::Missing => {
                            passed_over.push(id);
                        }
                    }
                }
            }
            self.forget_removed_in(txn).await?;
            Ok(purged)
        })
        .await
    }
}

impl TaskStore {
    /// Forgets the set-aside tasks that are no longer stored (purged by hand, or by the product's
    /// cascade), so the memory and the candidate exclusion do not grow with deleted rows.
    async fn forget_removed_in(&self, txn: &impl InTransaction) -> Result<()> {
        let remembered = self.set_aside_ids();
        if remembered.is_empty() {
            return Ok(());
        }
        let stored: BTreeSet<i64> = Entity::find()
            .select_only()
            .column(Column::Id)
            .filter(Column::Id.is_in(remembered))
            .into_tuple::<i64>()
            .all(txn)
            .await
            .map_err(database)?
            .into_iter()
            .collect();
        self.forget_removed(&stored);
        Ok(())
    }
}
