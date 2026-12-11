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
    ColumnTrait as _, Condition, EntityTrait as _, PaginatorTrait as _, QueryFilter as _,
    QueryOrder as _, QuerySelect as _,
};

use super::apply::{Applied, write_transition};
use super::claim::queued_or_held;
use super::entity::task::{Column, Entity, Model};
use super::quarantine::{recheck, report_quarantined};
use super::row::{StoredTask, UndecodableTask, decodable, status_str};
use super::walk::Candidates;
use super::{Result, SetAside, TaskStore, TaskStoreError, database};
use crate::{TaskEvent, TaskLifecycleState};

/// The most tasks one [`TaskStore::list`] page returns; a larger `limit` is cut to it.
pub(crate) const TASK_LIST_MAX_LIMIT: u64 = 100;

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
        let query = Entity::find_by_id(id).filter(Column::Namespace.eq(namespace.as_str()));
        match read_one(&self.db, query, id).await? {
            Some(Ok(row)) => StoredTask::decode(row)
                .map(Some)
                .map_err(TaskStoreError::from),
            Some(Err(task)) => Err(task.into()),
            None => Ok(None),
        }
    }

    /// Up to `limit` tasks (at most [`TASK_LIST_MAX_LIMIT`]) of `namespace` matching `filter`,
    /// newest first, with ids below `before` when it is set ([`TaskListing::next_before`] of the
    /// previous page). A task that does not decode (also one the driver cannot read) is not in
    /// [`TaskListing::tasks`]: it is reported in [`TaskListing::undecodable`], and the page goes
    /// on. The page's rows are read in one statement; only when one of them cannot be read are
    /// they read again one by one (by the page's ids, at most [`TASK_LIST_MAX_LIMIT`]).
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
        let limit = limit.min(TASK_LIST_MAX_LIMIT);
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
        let query = query.order_by_desc(Column::Id).limit(limit);
        let rows: Vec<std::result::Result<Model, UndecodableTask>> =
            match query.clone().all(&self.db).await {
                Ok(rows) => rows.into_iter().map(Ok).collect(),
                Err(error) if is_row_decode_failure(&error) => {
                    let ids: Vec<i64> = query
                        .select_only()
                        .column(Column::Id)
                        .into_tuple()
                        .all(&self.db)
                        .await
                        .map_err(database)?;
                    let mut rows = Vec::with_capacity(ids.len());
                    for id in ids {
                        // A row deleted between the ids and its read is left out.
                        if let Some(row) = read_one(&self.db, Entity::find_by_id(id), id).await? {
                            rows.push(row);
                        }
                    }
                    rows
                }
                Err(error) => return Err(database(error)),
            };
        let full = u64::try_from(rows.len()).is_ok_and(|read| read == limit);
        let last = rows.last().map(|row| match row {
            Ok(model) => model.id,
            Err(task) => task.id,
        });
        let mut listing = TaskListing {
            next_before: last.filter(|_| full),
            ..TaskListing::default()
        };
        for row in rows {
            match row.and_then(StoredTask::decode) {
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
    /// takes no place in `limit`; one that does not decode is quarantined.
    ///
    /// It is also the store's periodic reconcile, after the purge commits: it rechecks up to 256
    /// of the namespace's quarantined tasks and clears the mark of each that decodes now (a row
    /// repaired in place is claimed again after the next purge), then counts the namespace's
    /// set-aside tasks ([`SetAside`]) and logs when that namespace's total appears or grows
    /// (WARN) or drops to zero (INFO). A failed recheck or count is logged at WARN and changes
    /// nothing: the purge committed, and its count is returned.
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
        let backend = self.db.get_database_backend();
        let (purged, quarantined) = with_transaction(&self.db, async |txn| {
            let mut candidates = Candidates::new(
                Condition::all()
                    .add(Column::Namespace.eq(namespace.as_str()))
                    .add(Column::Status.is_in(terminal))
                    .add(Column::FinishedAt.lt(finished_before))
                    .add(decodable(backend)),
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
        report_quarantined(namespace, &quarantined);
        if let Err(error) = self.reconcile(namespace).await {
            aster_forge_logging::warn!(
                namespace = %namespace,
                error = &error as &dyn std::error::Error,
                "rechecking and counting the tasks set aside failed after a purge"
            );
        }
        Ok(purged)
    }

    /// Rechecks a batch of `namespace`'s quarantined tasks, then counts and reports its
    /// set-aside tasks.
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
        let backend = self.db.get_database_backend();
        let of_namespace = || Entity::find().filter(Column::Namespace.eq(namespace.as_str()));
        let count = |query: sea_orm::Select<Entity>| async move {
            query.count(&self.db).await.map_err(database)
        };
        let set_aside = SetAside {
            quarantined: count(of_namespace().filter(Column::QuarantinedAt.is_not_null())).await?,
            undecodable: count(
                of_namespace()
                    .filter(Column::QuarantinedAt.is_null())
                    .filter(Condition::not(decodable(backend))),
            )
            .await?,
            token_exhausted: count(
                of_namespace()
                    .filter(Column::QuarantinedAt.is_null())
                    .filter(decodable(backend))
                    .filter(queued_or_held())
                    .filter(Column::ProcessingToken.eq(i64::MAX)),
            )
            .await?,
        };
        self.record_set_aside(namespace, set_aside);
        Ok(())
    }
}

/// The row `query` reads (by `id`): `Some(Err)` when the driver could not read one of its values,
/// told from a failed statement.
async fn read_one(
    db: &impl sea_orm::ConnectionTrait,
    query: sea_orm::Select<Entity>,
    id: i64,
) -> Result<Option<std::result::Result<Model, UndecodableTask>>> {
    match query.one(db).await {
        Ok(row) => Ok(row.map(Ok)),
        Err(error) if is_row_decode_failure(&error) => {
            Ok(Some(Err(UndecodableTask::unreadable(id))))
        }
        Err(error) => Err(database(error)),
    }
}
