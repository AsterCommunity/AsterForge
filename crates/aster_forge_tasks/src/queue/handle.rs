//! The product's task queue handle (#695): queue, ensure, cancel, retry, read and purge tasks of
//! the product's namespace, typed by their kinds.

use std::time::Duration;

use aster_forge_api::{CursorPage, IdCursor, PageLimit};
use aster_forge_db::clock::WaitBound;
use aster_forge_db::transaction::InTransaction;
use aster_forge_utils::reverse_dns::ReverseDns;
use chrono::{DateTime, Utc};

use super::ensure::TaskEnqueueOutcome;
use super::kind::{TaskKind, TaskKindName};
use super::new_task::NewTask;
use super::store::apply::{Applied, TaskChange};
use super::store::query::TaskListFilter;
use super::store::row::StoredTask;
use super::store::{TaskStore, TaskStoreError};
use super::view::TaskView;
use crate::{EnsuredTask, TaskRefusal, TaskStatus, TaskWakeup};

/// The product's task queue: one per product namespace, cloned freely (clones share the store's
/// pool and the wakeup). Built at startup from the [`TaskStore`] the migrations made ready.
///
/// # Waking consumers
///
/// The queue's consumers poll, and wake early when [`Self::wake`] is called. A method that runs
/// in the product's transaction ([`Self::enqueue_in`], [`Self::ensure_in`], [`Self::retry_in`],
/// [`Self::cancel_in`]) cannot know when that transaction commits, so the product calls
/// [`Self::wake`] after the commit: right after it, or from the product's own
/// [`TransactionEffects`](aster_forge_db::transaction::TransactionEffects) when the outcome may
/// have committed (committed or unknown; an extra wake is harmless). [`Self::ensure`] commits
/// its own transaction and wakes them itself. A missed wake costs latency, never correctness:
/// the table is the queue, and every consumer polls it, at most `PollIntervals::idle_max` apart
/// when idle. `wake` reaches this process's consumers only; other instances find the task at
/// their next poll.
#[derive(Clone, Debug)]
pub struct TaskQueue {
    pub(super) store: TaskStore,
    pub(super) namespace: ReverseDns,
    pub(super) wakeup: TaskWakeup,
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
    /// The cancellation is requested: a worker running the task stops and finishes it; a queued
    /// task is claimed and finished by a consumer of its lane, without running the handler.
    /// Either way the kind's `on_finished_in` runs with the cancellation, in the transaction
    /// that writes `Canceled`.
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

/// Which kinds a [`TaskFilter`] selects.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TaskKindFilter {
    /// Every kind.
    #[default]
    Any,
    /// Only this kind.
    Only(TaskKindName),
    /// No kind: the filter matches nothing, for a product whose request named a kind it does not
    /// run.
    Nothing,
}

/// Which tasks [`TaskQueue::list`] returns and [`TaskQueue::count`] counts: all of the
/// namespace by default.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TaskFilter<'a> {
    /// Only this kind, or every kind, or none.
    pub kind: TaskKindFilter,
    /// Only these statuses (all when empty).
    pub statuses: &'a [TaskStatus],
    /// Only this subject (`user:7`).
    pub subject: Option<&'a str>,
}

/// One task of a page ([`TaskQueue::list`]), in its place in id order.
#[derive(Clone, Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "a page is almost all tasks: boxing them would allocate per task to shrink the rare \
              undecodable entry"
)]
pub enum TaskEntry {
    /// A task, read.
    Task(TaskView),
    /// A task whose row does not decode (written outside Forge): its id, so the product shows it
    /// where it stands instead of hiding it.
    Undecodable(i64),
}

impl TaskFilter<'_> {
    fn store_filter(&self) -> TaskListFilter<'_> {
        TaskListFilter {
            kind: self.kind,
            subject: self.subject,
            statuses: self.statuses,
        }
    }
}

/// Maps an ensured store task to its public view.
fn view_ensured(ensured: EnsuredTask<StoredTask>) -> EnsuredTask<TaskView> {
    match ensured {
        EnsuredTask::Enqueued(task) => EnsuredTask::Enqueued(TaskView::new(task)),
        EnsuredTask::AlreadyActive(task) => EnsuredTask::AlreadyActive(TaskView::new(task)),
        EnsuredTask::PreviouslyFailed(task) => EnsuredTask::PreviouslyFailed(TaskView::new(task)),
        EnsuredTask::DedupeKeyHeld(task) => EnsuredTask::DedupeKeyHeld(TaskView::new(task)),
    }
}

impl TaskQueue {
    /// The queue of `namespace`'s tasks over `store`, with a wakeup of its own that its
    /// consumers share.
    #[must_use]
    pub fn new(store: TaskStore, namespace: ReverseDns) -> Self {
        Self {
            store,
            namespace,
            wakeup: TaskWakeup::default(),
        }
    }

    /// Wakes this instance's consumers, after a commit that queued work: see
    /// [Waking consumers](Self#waking-consumers).
    pub fn wake(&self) {
        self.wakeup.notify();
    }

    /// The queue's wakeup, for a custom [`TaskConsumer`](crate::TaskConsumer) built outside
    /// [`Self::consumers`](crate::TaskConsumers) that must be woken by [`Self::wake`].
    #[must_use]
    pub const fn wakeup(&self) -> &TaskWakeup {
        &self.wakeup
    }

    /// Queues `task` in the product's transaction `txn`: it exists only if `txn` commits, so the
    /// product writes its own rows for the task (an owner, a side table) in the same transaction.
    /// Wake the consumers after the commit ([`Self::wake`]).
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

    /// At most one live task of `K` for `task`'s target: an active
    /// task is kept, a failed one is reported (nothing queued), and after none, a success or a
    /// cancellation a new task is queued. In a transaction of its own (see [`Self::ensure_in`]
    /// for the caller's transaction).
    ///
    /// `task`'s target is the product's identity of that work; Forge does not derive it from the
    /// kind, payload or subject (see [`NewTask::target`]). A task without a target is refused.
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
        let ensured = self.store.ensure(&self.namespace, row).await?;
        if matches!(ensured, EnsuredTask::Enqueued(_)) {
            self.wake();
        }
        Ok(view_ensured(ensured))
    }

    /// At most one live task of `K` for `task`'s target, like [`Self::ensure`], in the product's
    /// transaction `txn`: the product writes its own owner row in the same transaction, and the
    /// check, the enqueue and that row commit or roll back together. Wake the consumers after
    /// the commit ([`Self::wake`]).
    ///
    /// The target is the product's identity of the work, not a value Forge derives: a failed
    /// task reports [`EnsuredTask::PreviouslyFailed`] and blocks the next until an operator
    /// retries it, while a succeeded or canceled one is rebuilt. See [`NewTask::target`].
    ///
    /// # Errors
    ///
    /// [`TaskStoreError::InvalidEntry`] for a task without a target, and those of
    /// [`Self::enqueue_in`].
    pub async fn ensure_in<K: TaskKind>(
        &self,
        txn: &impl InTransaction,
        task: NewTask<K>,
    ) -> Result<EnsuredTask<TaskView>, TaskStoreError> {
        let row = task.row(self.display_now()?)?;
        Ok(view_ensured(
            self.store.ensure_in(txn, &self.namespace, row).await?,
        ))
    }

    /// Requests the cancellation of the task `id` in the product's transaction `txn`, after the
    /// product's own checks there (who may cancel, a scope lock), so the checks and the request
    /// commit together. Wake the consumers after the commit ([`Self::wake`]): a queued task is
    /// finished by a consumer of its lane, so until one claims it, it shows as cancel-requested
    /// (`Canceling`), and on a lane no consumer runs it stays so (as it would have stayed
    /// queued).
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
                // The lifecycle writes a request only as `Canceling`.
                Applied::Written { task, .. } => CancelOutcome::Requested(TaskView::new(task)),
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
    /// task's row lock). Wake the consumers after the commit ([`Self::wake`]).
    ///
    /// A failed task whose failure allows a manual retry is requeued; a failed task that does
    /// not answers [`RetryOutcome::NotRetryable`]; every task that has not failed, a canceled
    /// task included, answers [`RetryOutcome::NotFailed`] and changes nothing. A canceled task
    /// is terminal: retrying it means queueing a new task.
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
    /// A row that does not decode is [`TaskStoreError::CorruptRow`], unlike [`Self::list`],
    /// which keeps it on the page as [`TaskEntry::Undecodable`]: there is no page slot to put
    /// it in here.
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

    /// The task `id` of the namespace as `txn` sees it, without going through the pool: a task
    /// `txn` just enqueued or changed is visible, and on `SQLite` the read does not wait for the
    /// single writer connection `txn` holds.
    ///
    /// # Errors
    ///
    /// [`TaskStoreError::CorruptRow`] for a row that does not decode, and
    /// [`TaskStoreError::Database`].
    pub async fn find_in(
        &self,
        txn: &impl InTransaction,
        id: i64,
    ) -> Result<Option<TaskView>, TaskStoreError> {
        Ok(self
            .store
            .find_in(txn, &self.namespace, id)
            .await?
            .map(TaskView::new))
    }

    /// Whether any task of the namespace matches `filter` and, when `ids` is not empty, is one
    /// of `ids`; read inside `txn` (see [`Self::find_in`]). The read is a plain existence query
    /// (`SELECT id ... LIMIT 1`): it decodes no row, so an undecodable row still matches, and it
    /// takes no lock. `ids` is split into chunks that fit the backend's bind-parameter limit.
    ///
    /// # Errors
    ///
    /// [`TaskStoreError::Database`].
    pub async fn matches_in(
        &self,
        txn: &impl InTransaction,
        filter: &TaskFilter<'_>,
        ids: &[i64],
    ) -> Result<bool, TaskStoreError> {
        let store_filter = filter.store_filter();
        self.store
            .matches_in(txn, &self.namespace, &store_filter, ids)
            .await
    }

    /// Up to `limit` tasks matching `filter` (the store caps the page at 1,000, an overflow guard
    /// below which the product keeps its own limit), newest first, after `cursor`
    /// when it is set, with the total matching the filter read in the same snapshot. A task that
    /// does not decode is on the page in its place, as [`TaskEntry::Undecodable`].
    ///
    /// # Errors
    ///
    /// [`TaskStoreError::Database`].
    pub async fn list(
        &self,
        filter: &TaskFilter<'_>,
        limit: PageLimit,
        cursor: Option<&IdCursor>,
    ) -> Result<CursorPage<TaskEntry, IdCursor>, TaskStoreError> {
        let listing = self
            .store
            .list(
                &self.namespace,
                &filter.store_filter(),
                cursor.map(|cursor| cursor.id),
                limit,
            )
            .await?;
        let entries = listing
            .entries
            .into_iter()
            .map(|entry| match entry {
                Ok(task) => TaskEntry::Task(TaskView::new(task)),
                Err(undecodable) => TaskEntry::Undecodable(undecodable.id),
            })
            .collect();
        Ok(CursorPage::new(
            entries,
            listing.total,
            listing.limit.get(),
            listing.next_before.map(|id| IdCursor { id }),
        ))
    }

    /// How many tasks match `filter`: one `COUNT(*)` with [`Self::list`]'s filter, for an
    /// overview's counts (how many are queued, how many are running) without reading a page.
    ///
    /// # Errors
    ///
    /// [`TaskStoreError::Database`].
    pub async fn count(&self, filter: &TaskFilter<'_>) -> Result<u64, TaskStoreError> {
        self.store
            .count(&self.namespace, &filter.store_filter())
            .await
    }

    /// Deletes up to `limit` finished tasks matching `filter` that finished before
    /// `finished_before`, oldest first, and returns how many it deleted: an operator's cleanup
    /// with the cutoff the operator asked for (the periodic retention purge is the queue's
    /// upkeep, [`Self::upkeep`], which also rechecks the quarantined tasks). `filter`'s statuses
    /// are empty (every finished status) or finished ones only: a live status is refused with
    /// [`TaskStoreError::NonFinishedPurgeStatus`] and nothing is deleted; a kind filter of
    /// [`TaskKindFilter::Nothing`] deletes nothing. The tasks go in batches of at most 256, one
    /// transaction each.
    ///
    /// # Errors
    ///
    /// [`TaskStoreError::NonFinishedPurgeStatus`] (nothing deleted),
    /// [`TaskStoreError::Clock`] (nothing deleted) and [`TaskStoreError::Database`]; batches
    /// committed before it stay deleted.
    pub async fn purge_finished_before(
        &self,
        filter: &TaskFilter<'_>,
        finished_before: DateTime<Utc>,
        limit: u64,
    ) -> Result<u64, TaskStoreError> {
        self.store
            .purge_finished_before(
                &self.namespace,
                &filter.store_filter(),
                finished_before,
                limit,
            )
            .await
    }

    /// A retention purge (the queue's upkeep): tasks finished more than `retention` before the
    /// store's clock reading, with the same typed status check as
    /// [`Self::purge_finished_before`].
    pub(super) async fn purge_finished_retention(
        &self,
        filter: &TaskFilter<'_>,
        retention: Duration,
        limit: u64,
    ) -> Result<u64, TaskStoreError> {
        self.store
            .purge_finished(&self.namespace, &filter.store_filter(), retention, limit)
            .await
    }

    /// Test support (feature `test-support`, `[dev-dependencies]` only): a [`crate::TaskContext`] for
    /// `task`, a task read from this queue (for example through [`Self::find`]), without
    /// claiming or running it, so a product test can call a handler directly. `lease_ttl` and
    /// `heartbeat` are the runner's lease settings, `temp_dir` the attempt's scratch directory,
    /// and `shutdown` cancels the context as a runner's shutdown would.
    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn context_for_test(
        &self,
        task: &TaskView,
        lease_ttl: crate::LeaseTtl,
        heartbeat: Duration,
        temp_dir: std::path::PathBuf,
        shutdown: tokio_util::sync::CancellationToken,
    ) -> crate::TaskContext {
        crate::TaskContext::new(
            self.store.clone(),
            self.namespace.clone(),
            task.stored(),
            (lease_ttl, heartbeat),
            temp_dir,
            shutdown,
        )
    }

    /// A reading of the store's clock for times shown to operators (a new task's first step).
    fn display_now(&self) -> Result<DateTime<Utc>, TaskStoreError> {
        self.store
            .clock()
            .now_unlocked(WaitBound::NoLock)
            .map_err(TaskStoreError::Clock)
    }
}
