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
use aster_forge_db::transaction::{InTransaction, with_transaction};
use aster_forge_utils::reverse_dns::ReverseDns;
use chrono::{DateTime, TimeDelta, Utc};
use sea_orm::{
    ColumnTrait as _, Condition, EntityTrait as _, PaginatorTrait as _, QueryFilter as _,
    QueryOrder as _, QuerySelect as _,
};

use super::apply::{Applied, write_transition};
use super::claim::{CANDIDATE_PAGE, MAX_PASSED_OVER};
use super::entity::task::{Column, Entity};
use super::row::{StoredTask, UndecodableTask, decodable, status_str};
use super::{Result, TaskStore, TaskStoreError, database};
use crate::{TaskEvent, TaskLifecycleState};

/// A page of tasks ([`TaskStore::list`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct TaskListing {
    /// The tasks, newest first.
    pub(crate) tasks: Vec<StoredTask>,
    /// The tasks of the page that do not decode (written outside the store), newest first.
    pub(crate) undecodable: Vec<UndecodableTask>,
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
        StoredTask::decode(row)
            .map(Some)
            .map_err(TaskStoreError::from)
    }

    /// Up to `limit` tasks of `namespace` matching `filter`, newest first, with ids below
    /// `before` when it is set ([`TaskListing::next_before`] of the previous page). A task that
    /// does not decode is not in [`TaskListing::tasks`]: it is reported in
    /// [`TaskListing::undecodable`], and the page goes on.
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
            match StoredTask::decode(row) {
                Ok(task) => listing.tasks.push(task),
                Err(undecodable) => listing.undecodable.push(undecodable),
            }
        }
        Ok(listing)
    }

    /// Deletes up to `limit` tasks of `namespace` that finished more than `retention` ago,
    /// oldest first: each through the lifecycle's `Purge`, under its row lock taken with
    /// `SKIP LOCKED`. Returns how many were deleted. Product rows referencing a task
    /// (`ON DELETE CASCADE`) go with it.
    ///
    /// Candidates are read in pages in `(finished_at, id)` order, each page after the last row of
    /// the one before (keyset), and only rows the store can decode ([`decodable`]): a task
    /// another transaction holds (at most 256 per run) is passed over and the purge reads
    /// further, so neither it nor a row written outside the store takes a place in `limit`.
    ///
    /// It is also the store's periodic reconcile: it counts the namespace's tasks that do not
    /// decode and logs when that count changes (WARN while there are any, INFO when none is
    /// left). A repaired row needs nothing more: the next claim or purge selects it.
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
        let purged = with_transaction(&self.db, async |txn| {
            let mut after: Option<(DateTime<Utc>, i64)> = None;
            let mut passed_over: usize = 0;
            let mut purged: u64 = 0;
            while purged < limit && passed_over < MAX_PASSED_OVER {
                let mut page = Entity::find()
                    .select_only()
                    .column(Column::FinishedAt)
                    .column(Column::Id)
                    .filter(Column::Namespace.eq(namespace.as_str()))
                    .filter(Column::Status.is_in(terminal))
                    .filter(Column::FinishedAt.lt(finished_before))
                    .filter(decodable());
                if let Some((finished_at, id)) = after {
                    page = page.filter(
                        Condition::any()
                            .add(Column::FinishedAt.gt(finished_at))
                            .add(
                                Condition::all()
                                    .add(Column::FinishedAt.eq(finished_at))
                                    .add(Column::Id.gt(id)),
                            ),
                    );
                }
                let wanted = usize::try_from(limit.saturating_sub(purged)).unwrap_or(usize::MAX);
                let candidates: Vec<(DateTime<Utc>, i64)> = page
                    .order_by_asc(Column::FinishedAt)
                    .order_by_asc(Column::Id)
                    .limit(u64::try_from(wanted.max(CANDIDATE_PAGE)).unwrap_or(u64::MAX))
                    .into_tuple()
                    .all(txn)
                    .await
                    .map_err(database)?;
                if candidates.is_empty() {
                    break;
                }
                for (finished_at, id) in candidates {
                    if purged >= limit {
                        break;
                    }
                    after = Some((finished_at, id));
                    if purge_one(txn, id, finished_before, now).await? {
                        purged = purged.saturating_add(1);
                    } else {
                        passed_over = passed_over.saturating_add(1);
                    }
                }
            }
            Ok::<_, TaskStoreError>(purged)
        })
        .await?;
        let undecodable = Entity::find()
            .filter(Column::Namespace.eq(namespace.as_str()))
            .filter(Condition::not(decodable()))
            .count(&self.db)
            .await
            .map_err(database)?;
        self.record_undecodable(namespace, undecodable);
        Ok(purged)
    }
}

/// Deletes the finished task `id` through the lifecycle's `Purge` if no other transaction holds
/// it; whether it did.
async fn purge_one(
    txn: &impl InTransaction,
    id: i64,
    finished_before: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<bool> {
    let LockedOne::Found(row) = Entity::find_by_id(id)
        .one_for_update_skip_locked(txn)
        .await
        .map_err(database)?
    else {
        return Ok(false);
    };
    // A candidate is `decodable`; a row changed between the page and its lock may not be.
    let Ok(task) = StoredTask::decode(row.into_row()) else {
        return Ok(false);
    };
    let purge = TaskEvent::Purge { finished_before };
    Ok(write_transition(txn, task, &purge, now, |_| Vec::new()).await? == Applied::Purged)
}
