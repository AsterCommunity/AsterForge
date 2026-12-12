//! The product's task queue handle (#695): queue, ensure, cancel, retry, read and purge tasks of
//! the product's namespace, typed by their kinds.

use std::num::NonZeroU64;
use std::time::Duration;

use aster_forge_api::{CursorPage, IdCursor};
use aster_forge_db::clock::WaitBound;
use aster_forge_db::transaction::InTransaction;
use aster_forge_utils::reverse_dns::ReverseDns;
use chrono::{DateTime, Utc};

use super::kind::{TaskKind, TaskKindName};
use super::new_task::NewTask;
use super::store::apply::{Applied, TaskChange};
use super::store::query::TaskListFilter;
use super::store::{TaskStore, TaskStoreError};
use super::view::TaskView;
use crate::{EnsuredTask, TaskEnqueueOutcome, TaskLifecycleState, TaskPhase, TaskRefusal};

/// The product's task queue: one per product namespace, cloned freely (clones share the store's
/// pool). Built at startup from the [`TaskStore`] the migrations made ready.
#[derive(Clone, Debug)]
pub struct TaskQueue {
    store: TaskStore,
    namespace: ReverseDns,
}

/// What [`TaskQueue::enqueue_in`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
#[must_use]
pub enum Enqueued {
    /// The task was queued.
    Created(TaskView),
    /// A live task already held the dedupe key: that task, nothing queued.
    Deduplicated(TaskView),
}

/// What [`TaskQueue::cancel_in`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
#[must_use]
pub enum CancelOutcome {
    /// The task was queued, so it is canceled now.
    Canceled(TaskView),
    /// A worker runs the task: it is asked to stop, and acknowledges with the cancellation.
    Requested(TaskView),
    /// A cancellation was already requested.
    AlreadyRequested(TaskView),
    /// The task had finished: nothing changed.
    Finished(TaskView),
    /// No task of the namespace has this id.
    NotFound,
}

/// What [`TaskQueue::retry_in`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
#[must_use]
pub enum RetryOutcome {
    /// The failed task is queued again, its attempts and run reset.
    Requeued(TaskView),
    /// The task did not fail: nothing changed.
    NotFailed(TaskView),
    /// The task failed for good, and its failure allows no retry.
    NotRetryable(TaskView),
    /// No task of the namespace has this id.
    NotFound,
}

/// Which tasks [`TaskQueue::list`] returns: all of the namespace by default.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TaskFilter<'a> {
    /// Only this kind.
    pub kind: Option<TaskKindName>,
    /// Only these statuses (all when empty).
    pub statuses: &'a [TaskLifecycleState],
    /// Only this subject (`user:7`).
    pub subject: Option<&'a str>,
}

/// A page of tasks, newest first ([`TaskQueue::list`]).
#[derive(Clone, Debug)]
pub struct TaskPage {
    /// The page: its tasks, the total matching the filter (read in the same snapshot) and the
    /// cursor of the next page.
    pub page: CursorPage<TaskView, IdCursor>,
    /// The ids of the page's tasks that do not decode (written outside Forge): on the page, but
    /// not in its items.
    pub undecodable: Vec<i64>,
}

impl TaskQueue {
    /// The queue of `namespace`'s tasks over `store`.
    #[must_use]
    pub const fn new(store: TaskStore, namespace: ReverseDns) -> Self {
        Self { store, namespace }
    }

    /// Queues `task` in the product's transaction `txn`: it exists only if `txn` commits, so the
    /// product writes its own rows for the task (an owner, a side table) in the same transaction.
    ///
    /// # Errors
    ///
    /// [`TaskStoreError::Json`] for a payload that does not serialize, the store's refusals
    /// ([`TaskStoreError::InvalidEntry`]) and [`TaskStoreError::Database`].
    pub async fn enqueue_in<K: TaskKind>(
        &self,
        txn: &impl InTransaction,
        task: NewTask<K>,
    ) -> Result<Enqueued, TaskStoreError> {
        let row = task.row(self.display_now()?)?;
        Ok(
            match self.store.enqueue_in(txn, &self.namespace, row).await? {
                TaskEnqueueOutcome::Inserted(task) => Enqueued::Created(TaskView::new(task)),
                TaskEnqueueOutcome::Deduplicated(task) => {
                    Enqueued::Deduplicated(TaskView::new(task))
                }
            },
        )
    }

    /// At most one live task of `K` for `task`'s target, in a transaction of its own: an active
    /// task is kept, a failed one is reported (nothing queued), and after none, a success or a
    /// cancellation a new task is queued.
    ///
    /// # Errors
    ///
    /// [`TaskStoreError::InvalidEntry`] for a task without a target, and those of
    /// [`Self::enqueue_in`].
    pub async fn ensure<K: TaskKind>(
        &self,
        task: NewTask<K>,
    ) -> Result<EnsuredTask<TaskView>, TaskStoreError> {
        let row = task.row(self.display_now()?)?;
        Ok(match self.store.ensure(&self.namespace, row).await? {
            EnsuredTask::Enqueued(task) => EnsuredTask::Enqueued(TaskView::new(task)),
            EnsuredTask::AlreadyActive(task) => EnsuredTask::AlreadyActive(TaskView::new(task)),
            EnsuredTask::PreviouslyFailed(task) => {
                EnsuredTask::PreviouslyFailed(TaskView::new(task))
            }
            EnsuredTask::DedupeKeyHeld(task) => EnsuredTask::DedupeKeyHeld(TaskView::new(task)),
        })
    }

    /// Cancels the task `id` in the product's transaction `txn`, after the product's own checks
    /// there (who may cancel, a scope lock), so the checks and the cancellation commit together.
    ///
    /// # Errors
    ///
    /// [`TaskStoreError::CorruptRow`] for a row that does not decode, and
    /// [`TaskStoreError::Database`].
    pub async fn cancel_in(
        &self,
        txn: &impl InTransaction,
        id: i64,
    ) -> Result<CancelOutcome, TaskStoreError> {
        Ok(
            match self
                .store
                .apply_in(txn, &self.namespace, id, &TaskChange::RequestCancel)
                .await?
            {
                Applied::Written { task, .. } => match task.state.phase {
                    TaskPhase::Canceling { .. } => CancelOutcome::Requested(TaskView::new(task)),
                    TaskPhase::Pending { .. }
                    | TaskPhase::Retry { .. }
                    | TaskPhase::Processing { .. }
                    | TaskPhase::Succeeded { .. }
                    | TaskPhase::Failed { .. }
                    | TaskPhase::Canceled { .. } => CancelOutcome::Canceled(TaskView::new(task)),
                },
                Applied::Refused {
                    task,
                    refusal: TaskRefusal::AlreadyRequested,
                } => CancelOutcome::AlreadyRequested(TaskView::new(task)),
                // The lifecycle refuses a cancellation only as already requested or finished.
                Applied::Refused { task, .. } => CancelOutcome::Finished(TaskView::new(task)),
                Applied::Purged | Applied::Missing => CancelOutcome::NotFound,
            },
        )
    }

    /// Queues the failed task `id` again in the product's transaction `txn`, as an operator's
    /// retry: attempts and the run's columns reset, the stored steps start over (under the
    /// task's row lock).
    ///
    /// # Errors
    ///
    /// [`TaskStoreError::CorruptRow`] for a row that does not decode, and
    /// [`TaskStoreError::Database`].
    pub async fn retry_in(
        &self,
        txn: &impl InTransaction,
        id: i64,
    ) -> Result<RetryOutcome, TaskStoreError> {
        let change = TaskChange::ManualRetry;
        Ok(
            match self
                .store
                .apply_in(txn, &self.namespace, id, &change)
                .await?
            {
                Applied::Written { task, .. } => RetryOutcome::Requeued(TaskView::new(task)),
                Applied::Refused {
                    task,
                    refusal: TaskRefusal::NotRetryable,
                } => RetryOutcome::NotRetryable(TaskView::new(task)),
                Applied::Refused { task, .. } => RetryOutcome::NotFailed(TaskView::new(task)),
                Applied::Purged | Applied::Missing => RetryOutcome::NotFound,
            },
        )
    }

    /// The task `id` of the namespace, as stored now.
    ///
    /// # Errors
    ///
    /// [`TaskStoreError::CorruptRow`] for a row that does not decode, and
    /// [`TaskStoreError::Database`].
    pub async fn find(&self, id: i64) -> Result<Option<TaskView>, TaskStoreError> {
        Ok(self
            .store
            .find(&self.namespace, id)
            .await?
            .map(TaskView::new))
    }

    /// Up to `limit` tasks matching `filter` (at least one; the store caps the page at 1,000, an
    /// overflow guard below which the product keeps its own limit), newest first, after `cursor`
    /// when it is set, with the total matching the filter read in the same snapshot. A task that
    /// does not decode is not in the page's items; its id is in [`TaskPage::undecodable`].
    ///
    /// # Errors
    ///
    /// [`TaskStoreError::Database`].
    pub async fn list(
        &self,
        filter: &TaskFilter<'_>,
        limit: u64,
        cursor: Option<&IdCursor>,
    ) -> Result<TaskPage, TaskStoreError> {
        let limit = NonZeroU64::new(limit).unwrap_or(NonZeroU64::MIN);
        let listing = self
            .store
            .list(
                &self.namespace,
                &TaskListFilter {
                    kind: filter.kind.map(TaskKindName::as_str),
                    subject: filter.subject,
                    statuses: filter.statuses,
                },
                cursor.map(|cursor| cursor.id),
                limit,
            )
            .await?;
        Ok(TaskPage {
            page: CursorPage::new(
                listing.tasks.into_iter().map(TaskView::new).collect(),
                listing.total,
                limit.get(),
                listing.next_before.map(|id| IdCursor { id }),
            ),
            undecodable: listing
                .undecodable
                .into_iter()
                .map(|task| task.id)
                .collect(),
        })
    }

    /// Deletes up to `limit` tasks that finished more than `retention` ago, oldest first, and
    /// rechecks the namespace's quarantined tasks: the product runs it periodically, whatever its
    /// retention, since the recheck is what readmits a repaired task. Returns how many it
    /// deleted.
    ///
    /// # Errors
    ///
    /// [`TaskStoreError::Clock`] and [`TaskStoreError::Database`]; nothing is deleted then.
    pub async fn purge_finished(
        &self,
        retention: Duration,
        limit: u64,
    ) -> Result<u64, TaskStoreError> {
        self.store
            .purge_finished(&self.namespace, retention, limit)
            .await
    }

    /// A reading of the store's clock for times shown to operators (a new task's first step).
    fn display_now(&self) -> Result<DateTime<Utc>, TaskStoreError> {
        self.store
            .clock()
            .now_unlocked(WaitBound::NoLock)
            .map_err(TaskStoreError::Clock)
    }
}
