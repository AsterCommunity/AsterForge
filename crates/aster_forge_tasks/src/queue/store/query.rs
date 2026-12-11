//! Reads (one task, a page of tasks) and retention.

#![cfg_attr(
    not(all(test, feature = "migrations")),
    expect(
        dead_code,
        reason = "the queue handle (#695 PR 2) is the store's caller; until then only the tests are"
    )
)]

use std::time::Duration;

use aster_forge_db::DbError;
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
use super::entity::task::{Column, Entity, Model};
use super::row::{StoredTask, UndecodableTask, decodable, status_str};
use super::walk::Candidates;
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
    /// [`TaskStoreError::CorruptRow`] for a row that does not decode (also one the driver cannot
    /// read), and [`TaskStoreError::Database`].
    pub(crate) async fn find(&self, namespace: &ReverseDns, id: i64) -> Result<Option<StoredTask>> {
        let query = Entity::find_by_id(id).filter(Column::Namespace.eq(namespace.as_str()));
        match read_one(&self.db, query, id).await? {
            Read::Row(row) => StoredTask::decode(*row)
                .map(Some)
                .map_err(TaskStoreError::from),
            Read::Unreadable(task) => Err(task.into()),
            Read::Absent => Ok(None),
        }
    }

    /// Up to `limit` tasks of `namespace` matching `filter`, newest first, with ids below
    /// `before` when it is set ([`TaskListing::next_before`] of the previous page). A task that
    /// does not decode (also one the driver cannot read) is not in [`TaskListing::tasks`]: it is
    /// reported in [`TaskListing::undecodable`], and the page goes on. The page's ids are read
    /// first; its rows are then read together, or one by one when one of them cannot be read.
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
        let ids: Vec<i64> = query
            .select_only()
            .column(Column::Id)
            .order_by_desc(Column::Id)
            .limit(limit)
            .into_tuple()
            .all(&self.db)
            .await
            .map_err(database)?;
        let full = u64::try_from(ids.len()).is_ok_and(|read| read == limit);
        let mut listing = TaskListing {
            next_before: ids.last().copied().filter(|_| full),
            ..TaskListing::default()
        };
        let rows = match Entity::find()
            .filter(Column::Id.is_in(ids.iter().copied()))
            .order_by_desc(Column::Id)
            .all(&self.db)
            .await
        {
            Ok(rows) => rows
                .into_iter()
                .map(|row| Read::Row(Box::new(row)))
                .collect(),
            Err(error) if is_row_decode_failure(&error) => {
                let mut rows = Vec::with_capacity(ids.len());
                for id in ids {
                    rows.push(read_one(&self.db, Entity::find_by_id(id), id).await?);
                }
                rows
            }
            Err(error) => return Err(database(error)),
        };
        for row in rows {
            match row {
                Read::Row(row) => match StoredTask::decode(*row) {
                    Ok(task) => listing.tasks.push(task),
                    Err(undecodable) => listing.undecodable.push(undecodable),
                },
                Read::Unreadable(task) => listing.undecodable.push(task),
                // Deleted between the ids and the rows.
                Read::Absent => {}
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
    /// transaction holds or one that does not decode is passed over (at most 256 per run) and the
    /// purge reads further, so neither takes a place in `limit`.
    ///
    /// It is also the store's periodic reconcile: after the purge commits it counts the
    /// namespace's tasks that do not decode (those [`decodable`] tells, and those the walk met)
    /// and logs when that namespace's count changes (WARN while there are any, INFO when none is
    /// left). A repaired row needs nothing more: the next claim or purge selects it. A failed
    /// count is logged at WARN and changes nothing: the purge committed and its count is returned.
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
        let (purged, met) = with_transaction(&self.db, async |txn| {
            let mut candidates = Candidates::new(
                Condition::all()
                    .add(Column::Namespace.eq(namespace.as_str()))
                    .add(Column::Status.is_in(terminal))
                    .add(Column::FinishedAt.lt(finished_before))
                    .add(decodable(backend)),
                Column::FinishedAt,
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
            let met = u64::try_from(candidates.undecodable().len()).unwrap_or(u64::MAX);
            Ok::<_, TaskStoreError>((purged, met))
        })
        .await?;
        match Entity::find()
            .filter(Column::Namespace.eq(namespace.as_str()))
            .filter(Condition::not(decodable(backend)))
            .count(&self.db)
            .await
        {
            Ok(counted) => {
                self.record_undecodable(namespace, counted.saturating_add(met));
            }
            Err(error) => {
                let error = DbError::from(error);
                aster_forge_logging::warn!(
                    namespace = %namespace,
                    error = &error as &dyn std::error::Error,
                    "counting the tasks that do not decode failed after a purge"
                );
            }
        }
        Ok(purged)
    }
}

/// One row as read by id.
enum Read {
    Row(Box<Model>),
    /// The driver could not read a value of the row.
    Unreadable(UndecodableTask),
    Absent,
}

/// The row `query` reads (by `id`), telling a row the driver cannot read from a failed statement.
async fn read_one(
    db: &impl sea_orm::ConnectionTrait,
    query: sea_orm::Select<Entity>,
    id: i64,
) -> Result<Read> {
    match query.one(db).await {
        Ok(Some(row)) => Ok(Read::Row(Box::new(row))),
        Ok(None) => Ok(Read::Absent),
        Err(error) if is_row_decode_failure(&error) => {
            Ok(Read::Unreadable(UndecodableTask::unreadable(id)))
        }
        Err(error) => Err(database(error)),
    }
}
