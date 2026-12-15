//! Reads (one task, a page of tasks) and retention.

use std::time::Duration;

use aster_forge_api::PageLimit;
use aster_forge_db::clock::WaitBound;
use aster_forge_db::retention;
use aster_forge_db::transaction::{with_read_snapshot, with_transaction};
use aster_forge_utils::reverse_dns::ReverseDns;
use chrono::{DateTime, Utc};
use sea_orm::{
    ColumnTrait as _, Condition, EntityTrait as _, PaginatorTrait as _, QueryFilter as _,
    QueryOrder as _, QuerySelect as _,
};

use super::apply::{Applied, write_transition};
use super::entity::task::{Column, Entity};
use super::quarantine::recheck;
use super::row::{ReadRow, StoredTask, UndecodableTask, status_str};
use super::walk::Candidates;
use super::{Result, TaskStore, TaskStoreError, database};
use crate::{TaskEvent, TaskStatus};

/// The ceiling on one [`TaskStore::list`] page: an overflow guard, not a page size. A product
/// pages with its own smaller limit (`AsterDrive`'s `task_list_max_limit` setting, at most 1000;
/// `AsterYggdrasil`'s 100), and a larger `limit` is cut to this.
pub(crate) const TASK_LIST_LIMIT_CEILING: u64 = 1_000;

/// A page of tasks ([`TaskStore::list`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TaskListing {
    /// The page's tasks, newest first; a task that does not decode (written outside the store)
    /// in its place.
    pub(crate) entries: Vec<std::result::Result<StoredTask, UndecodableTask>>,
    /// How many tasks match the filter, whatever the cursor, read in the page's snapshot.
    pub(crate) total: u64,
    /// The page size, cut to [`TASK_LIST_LIMIT_CEILING`].
    pub(crate) limit: PageLimit,
    /// The `before` of the next page: the last id of this one, when another page follows.
    pub(crate) next_before: Option<i64>,
}

/// Which tasks a listing returns or a purge deletes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct TaskListFilter<'a> {
    /// Only this kind.
    pub(crate) kind: Option<&'a str>,
    /// Only this subject.
    pub(crate) subject: Option<&'a str>,
    /// Only these statuses (all when empty).
    pub(crate) statuses: &'a [TaskStatus],
}

impl TaskListFilter<'_> {
    /// The tasks of `namespace` a listing and a count take: this filter's kind and subject, and
    /// its statuses when it names any (every status otherwise, a row whose status does not
    /// decode included).
    fn select(&self, namespace: &ReverseDns) -> sea_orm::Select<Entity> {
        let statuses = (!self.statuses.is_empty()).then_some(self.statuses);
        Entity::find().filter(self.condition(namespace, statuses))
    }

    /// The tasks of `namespace` with this filter's kind and subject and, when `statuses` is set,
    /// one of them (none when it is empty). Without it, a row whose status does not decode
    /// matches too.
    fn condition(&self, namespace: &ReverseDns, statuses: Option<&[TaskStatus]>) -> Condition {
        let mut condition = Condition::all().add(Column::Namespace.eq(namespace.as_str()));
        if let Some(kind) = self.kind {
            condition = condition.add(Column::Kind.eq(kind));
        }
        if let Some(subject) = self.subject {
            condition = condition.add(Column::Subject.eq(subject));
        }
        match statuses {
            Some(statuses) => {
                condition.add(Column::Status.is_in(statuses.iter().copied().map(status_str)))
            }
            None => condition,
        }
    }
}

/// The statuses a purge deletes.
const FINISHED: [TaskStatus; 3] = [
    TaskStatus::Succeeded,
    TaskStatus::Failed,
    TaskStatus::Canceled,
];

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
    /// ([`TaskListing::next_before`] of the previous page), and how many match in all: the count
    /// and the page are read in one read-only snapshot, so they describe the same committed
    /// state. A task that does not decode (also one the driver cannot read) is on the page as
    /// its [`UndecodableTask`], and the page goes on.
    ///
    /// # Errors
    ///
    /// [`TaskStoreError::Database`].
    pub(crate) async fn list(
        &self,
        namespace: &ReverseDns,
        filter: &TaskListFilter<'_>,
        before: Option<i64>,
        limit: PageLimit,
    ) -> Result<TaskListing> {
        let limit = limit.at_most(TASK_LIST_LIMIT_CEILING);
        let mut query = filter.select(namespace);
        let counted = query.clone();
        if let Some(before) = before {
            query = query.filter(Column::Id.lt(before));
        }
        let page = query
            .order_by_desc(Column::Id)
            .limit(limit.overfetch())
            .into_model::<ReadRow>();
        let (total, mut rows) = with_read_snapshot(&self.db, async |snapshot| {
            let total = counted.count(snapshot).await.map_err(database)?;
            let rows = page.all(snapshot).await.map_err(database)?;
            Ok::<_, TaskStoreError>((total, rows))
        })
        .await?;
        let keep = usize::try_from(limit.get()).unwrap_or(usize::MAX);
        let more = rows.len() > keep;
        rows.truncate(keep);
        Ok(TaskListing {
            total,
            limit,
            next_before: rows.last().map(ReadRow::id).filter(|_| more),
            entries: rows.into_iter().map(ReadRow::decode).collect(),
        })
    }

    /// How many tasks of `namespace` match `filter`: one `COUNT(*)`, as [`Self::list`] counts
    /// its total.
    ///
    /// # Errors
    ///
    /// [`TaskStoreError::Database`].
    pub(crate) async fn count(
        &self,
        namespace: &ReverseDns,
        filter: &TaskListFilter<'_>,
    ) -> Result<u64> {
        filter
            .select(namespace)
            .count(&self.db)
            .await
            .map_err(database)
    }

    /// Deletes up to `limit` tasks of `namespace` matching `filter` (its statuses narrowed to the
    /// finished ones; all finished ones when it names none) that finished more than `retention`
    /// ago, oldest first: each through the lifecycle's `Purge`, under its row lock taken with
    /// `SKIP LOCKED`. Returns how many were deleted. Product rows referencing a task
    /// (`ON DELETE CASCADE`) go with it.
    ///
    /// The tasks go in batches of at most `aster_forge_db::retention::DELETE_BATCH` (256), one
    /// transaction each, so no transaction holds the writer lock (`SQLite`) or its row locks for
    /// long, and a failure keeps the batches committed before it; the call ends at a short batch
    /// or when `limit` is spent. Each batch walks the candidates afresh in `(finished_at, id)`
    /// order ([`Candidates`]): a task another transaction holds is passed over (at most 256 per
    /// batch) and the walk reads further, so it takes no place in the batch; one that does not
    /// decode is quarantined (one WARN per batch).
    ///
    /// A retention reaching back before the Unix epoch (`Duration::MAX`, say) sends no query and
    /// deletes nothing. The quarantine recheck is [`Self::reconcile`], a step of its own.
    ///
    /// The clock is read once, before the first batch, whose transaction may wait for another
    /// writer at its `BEGIN` (`SQLite`'s writer lock); every row lock after it is taken with
    /// `SKIP LOCKED`. A reading older by that wait only makes the purge delete less.
    ///
    /// # Errors
    ///
    /// [`TaskStoreError::Clock`] (nothing deleted) and [`TaskStoreError::Database`]; batches
    /// committed before it stay deleted.
    pub(crate) async fn purge_finished(
        &self,
        namespace: &ReverseDns,
        filter: &TaskListFilter<'_>,
        retention: Duration,
        limit: u64,
    ) -> Result<u64> {
        let now = self
            .clock
            .now_unlocked(WaitBound::RowLocksOf(
                "another task write transaction, at BEGIN on SQLite",
            ))
            .map_err(TaskStoreError::Clock)?;
        let Some(finished_before) = retention::cutoff(now, retention) else {
            return Ok(0);
        };
        let statuses: Vec<TaskStatus> = if filter.statuses.is_empty() {
            FINISHED.to_vec()
        } else {
            FINISHED
                .into_iter()
                .filter(|status| filter.statuses.contains(status))
                .collect()
        };
        let mut purged: u64 = 0;
        while purged < limit {
            let batch = limit
                .saturating_sub(purged)
                .min(u64::from(retention::DELETE_BATCH));
            let (deleted, quarantined) = with_transaction(&self.db, async |txn| {
                let mut candidates = Candidates::new(
                    filter
                        .condition(namespace, Some(&statuses))
                        .add(Column::FinishedAt.lt(finished_before)),
                    Column::FinishedAt,
                    now,
                );
                let mut deleted: u64 = 0;
                while deleted < batch {
                    let wanted =
                        usize::try_from(batch.saturating_sub(deleted)).unwrap_or(usize::MAX);
                    let Some(task) = candidates.next(txn, wanted).await? else {
                        break;
                    };
                    let purge = TaskEvent::Purge { finished_before };
                    if write_transition(txn, task, &purge, now, |_| Vec::new()).await?
                        == Applied::Purged
                    {
                        deleted = deleted.saturating_add(1);
                    } else {
                        candidates.pass_over();
                    }
                }
                Ok::<_, TaskStoreError>((deleted, candidates.into_quarantined()))
            })
            .await?;
            self.announce_quarantined(namespace, &quarantined);
            purged = purged.saturating_add(deleted);
            aster_forge_db::pause_point!("tasks_purge.batch_committed");
            // A short batch: no candidate is left (or the walk passed over or set aside its cap).
            if deleted < batch {
                break;
            }
        }
        Ok(purged)
    }

    /// How many of `namespace`'s tasks are queued (pending or due for a retry, not set aside),
    /// and how long the oldest of them has been queued, read for the consumers' metrics.
    ///
    /// # Errors
    ///
    /// [`TaskStoreError::Clock`] and [`TaskStoreError::Database`].
    pub(crate) async fn backlog(&self, namespace: &ReverseDns) -> Result<(u64, Duration)> {
        let queued = Entity::find()
            .filter(Column::Namespace.eq(namespace.as_str()))
            .filter(Column::Status.is_in([
                status_str(TaskStatus::Pending),
                status_str(TaskStatus::Retry),
            ]))
            .filter(Column::QuarantinedAt.is_null());
        let pending = queued.clone().count(&self.db).await.map_err(database)?;
        let oldest: Option<DateTime<Utc>> = queued
            .select_only()
            .column(Column::CreatedAt)
            .order_by_asc(Column::CreatedAt)
            .into_tuple()
            .one(&self.db)
            .await
            .map_err(database)?;
        let now = self
            .clock
            .now_unlocked(WaitBound::NoLock)
            .map_err(TaskStoreError::Clock)?;
        let age = oldest
            .and_then(|oldest| now.signed_duration_since(oldest).to_std().ok())
            .unwrap_or_default();
        Ok((pending, age))
    }

    /// The store's periodic reconcile, which the tasks domain's upkeep runs on every pass,
    /// whatever the retention (it is what readmits repaired rows): rechecks up to 256 of
    /// `namespace`'s quarantined tasks and clears the mark of each that decodes now (a row
    /// repaired in place is claimed again after it), then counts the namespace's quarantined
    /// tasks: WARN for tasks this process has not reported yet, INFO when none is left.
    ///
    /// # Errors
    ///
    /// [`TaskStoreError::Database`]; a recheck that committed stays.
    pub(crate) async fn reconcile(&self, namespace: &ReverseDns) -> Result<()> {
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
