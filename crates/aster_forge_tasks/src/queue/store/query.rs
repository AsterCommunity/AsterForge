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
use aster_forge_db::is_row_decode_failure;
use aster_forge_db::transaction::with_transaction;
use aster_forge_utils::reverse_dns::ReverseDns;
use chrono::{DateTime, TimeDelta, Utc};
use sea_orm::{
    ColumnTrait as _, Condition, DbErr, EntityTrait as _, FromQueryResult, PaginatorTrait as _,
    QueryFilter as _, QueryOrder as _, QueryResult, QuerySelect as _,
};

use super::apply::{Applied, write_transition};
use super::entity::task::{Column, Entity, Model};
use super::quarantine::recheck;
use super::row::{StoredTask, UndecodableTask, status_str};
use super::walk::Candidates;
use super::{Result, TaskStore, TaskStoreError, database};
use crate::{TaskEvent, TaskLifecycleState};

/// The ceiling on one [`TaskStore::list`] page: an overflow guard, not a page size. A product
/// pages with its own smaller limit (`AsterDrive`'s `task_list_max_limit` setting, at most 1000;
/// `AsterYggdrasil`'s 100), and a larger `limit` is cut to this.
pub(crate) const TASK_LIST_LIMIT_CEILING: u64 = 1_000;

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
    /// [`TaskStoreError::CorruptRow`] for a row that does not decode (also one the driver cannot
    /// read), and [`TaskStoreError::Database`].
    pub(crate) async fn find(&self, namespace: &ReverseDns, id: i64) -> Result<Option<StoredTask>> {
        Entity::find_by_id(id)
            .filter(Column::Namespace.eq(namespace.as_str()))
            .into_model::<ReadRow>()
            .one(&self.db)
            .await
            .map_err(database)?
            .map(ReadRow::decode)
            .transpose()
            .map_err(TaskStoreError::from)
    }

    /// Up to `limit` tasks (at most [`TASK_LIST_LIMIT_CEILING`]) of `namespace` matching
    /// `filter`, newest first, with ids below `before` when it is set
    /// ([`TaskListing::next_before`] of the previous page), read in one statement. A task that
    /// does not decode (also one the driver cannot read) is not in [`TaskListing::tasks`]: it is
    /// reported in [`TaskListing::undecodable`], and the page goes on.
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
        let limit = limit.min(TASK_LIST_LIMIT_CEILING);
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
            .into_model::<ReadRow>()
            .all(&self.db)
            .await
            .map_err(database)?;
        let full = u64::try_from(rows.len()).is_ok_and(|read| read == limit);
        let last = rows.last().map(ReadRow::id);
        let mut listing = TaskListing {
            next_before: last.filter(|_| full),
            ..TaskListing::default()
        };
        for row in rows {
            match row.decode() {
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
    /// Candidates are walked in `(finished_at, id)` order ([`Candidates`]): a task another
    /// transaction holds is passed over (at most 256 per run) and the purge reads further, so it
    /// takes no place in `limit`; one that does not decode is quarantined (one WARN per purge).
    ///
    /// It is also the store's periodic reconcile, after the purge commits: it rechecks up to 256
    /// of the namespace's quarantined tasks and clears the mark of each that decodes now (a row
    /// repaired in place is claimed again after the next purge), then counts the namespace's
    /// quarantined tasks: WARN for tasks this process has not reported yet, INFO when none is
    /// left. A failed recheck or count is logged at WARN and changes nothing: the purge
    /// committed, and its count is returned. Every namespace's purge runs periodically, whatever
    /// its retention: it is what readmits repaired rows.
    ///
    /// The clock is read before the transaction, which may wait for another writer at its
    /// `BEGIN` (`SQLite`'s writer lock); every row lock after it is taken with `SKIP LOCKED`. A
    /// reading older by that wait only makes the purge delete less.
    ///
    /// # Errors
    ///
    /// [`TaskStoreError::Clock`] and [`TaskStoreError::Database`] before or in the purge's
    /// transaction; nothing is deleted then.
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
        let (purged, quarantined) = with_transaction(&self.db, async |txn| {
            let mut candidates = Candidates::new(
                Condition::all()
                    .add(Column::Namespace.eq(namespace.as_str()))
                    .add(Column::Status.is_in(terminal))
                    .add(Column::FinishedAt.lt(finished_before)),
                Column::FinishedAt,
                now,
            );
            let mut purged: u64 = 0;
            while purged < limit {
                let wanted = usize::try_from(limit.saturating_sub(purged)).unwrap_or(usize::MAX);
                let Some(task) = candidates.next(txn, wanted).await? else {
                    break;
                };
                let purge = TaskEvent::Purge { finished_before };
                if write_transition(txn, task, &purge, now, |_| Vec::new()).await?
                    == Applied::Purged
                {
                    purged = purged.saturating_add(1);
                } else {
                    candidates.pass_over();
                }
            }
            Ok::<_, TaskStoreError>((purged, candidates.into_quarantined()))
        })
        .await?;
        aster_forge_db::pause_point!("tasks_purge.committed");
        self.announce_quarantined(namespace, &quarantined);
        if let Err(error) = self.reconcile(namespace).await {
            aster_forge_logging::warn!(
                namespace = %namespace,
                error = &error as &dyn std::error::Error,
                "rechecking and counting the quarantined tasks failed after a purge"
            );
        }
        Ok(purged)
    }

    /// Rechecks a batch of `namespace`'s quarantined tasks, then counts and reports them.
    async fn reconcile(&self, namespace: &ReverseDns) -> Result<()> {
        let after = self.with_report(namespace, |report| report.recheck_after);
        let (cleared, next) =
            with_transaction(&self.db, async |txn| recheck(txn, namespace, after).await).await?;
        self.with_report(namespace, |report| report.recheck_after = next);
        if cleared > 0 {
            aster_forge_logging::info!(
                namespace = %namespace,
                tasks = cleared,
                "quarantined tasks decode again and are claimable"
            );
        }
        let quarantined = Entity::find()
            .filter(Column::Namespace.eq(namespace.as_str()))
            .filter(Column::QuarantinedAt.is_not_null())
            .count(&self.db)
            .await
            .map_err(database)?;
        self.record_quarantined(namespace, quarantined);
        Ok(())
    }
}

/// A row as read, or the task whose row the driver could not read (a value out of its type's
/// range or format, [`is_row_decode_failure`]): one statement reads a page and a bad row is no
/// error for the rest.
struct ReadRow(std::result::Result<Model, UndecodableTask>);

impl ReadRow {
    fn id(&self) -> i64 {
        match &self.0 {
            Ok(model) => model.id,
            Err(task) => task.id,
        }
    }

    fn decode(self) -> std::result::Result<StoredTask, UndecodableTask> {
        self.0.and_then(StoredTask::decode)
    }
}

impl FromQueryResult for ReadRow {
    fn from_query_result(row: &QueryResult, pre: &str) -> std::result::Result<Self, DbErr> {
        match Model::from_query_result(row, pre) {
            Ok(model) => Ok(Self(Ok(model))),
            Err(error) if is_row_decode_failure(&error) => {
                let id: i64 = row.try_get(pre, "id")?;
                Ok(Self(Err(UndecodableTask::unreadable(id))))
            }
            Err(error) => Err(error),
        }
    }
}
