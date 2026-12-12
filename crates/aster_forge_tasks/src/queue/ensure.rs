//! Idempotent "ensure an active task" dispatch for request-triggered background work.
//!
//! A request path that needs a background artifact (a thumbnail, a texture preview) asks for it
//! repeatedly while the artifact is missing. [`ensure_active_task`] turns those requests into at
//! most one live task per target, using the product's own task table through two injected
//! operations: look up the latest task for the target, and enqueue a new one.

use std::future::Future;

use crate::TaskRecord;

/// Product-neutral lifecycle state of a persisted background task.
///
/// Products map their own status enum into this set with an exhaustive `match`, so a new product
/// status fails to compile until it is classified here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TaskLifecycleState {
    /// Queued and waiting for a worker.
    Pending,
    /// Claimed by a worker under a processing lease.
    Processing,
    /// Cancellation was requested while a worker still holds the task.
    Canceling,
    /// Failed with a retryable error and waiting for the next attempt.
    Retry,
    /// Finished successfully.
    Succeeded,
    /// Finished with a permanent failure.
    Failed,
    /// Stopped by cancellation before completing.
    Canceled,
}

impl TaskLifecycleState {
    /// Every state, in declaration order.
    pub const ALL: [Self; 7] = [
        Self::Pending,
        Self::Processing,
        Self::Canceling,
        Self::Retry,
        Self::Succeeded,
        Self::Failed,
        Self::Canceled,
    ];

    /// Returns whether a task in this state still owns its target, so a new one must not start.
    #[must_use]
    pub const fn is_active(self) -> bool {
        matches!(self.disposition(), Disposition::Active)
    }
}

/// Read-only lifecycle view over a product task row.
pub trait LifecycleTaskRecord {
    /// Current lifecycle state of the persisted task.
    fn lifecycle_state(&self) -> TaskLifecycleState;
}

/// Result of the product's enqueue operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskEnqueueOutcome<T> {
    /// A new task row was durably inserted.
    Inserted(T),
    /// The insert lost a dedupe-key race; this is the row that holds the key.
    Deduplicated(T),
}

/// Outcome of [`ensure_active_task`]. Each variant carries the task row it was decided on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnsuredTask<T> {
    /// This call inserted a new task.
    Enqueued(T),
    /// A task for the target is already pending, running, canceling or waiting to retry.
    AlreadyActive(T),
    /// The latest task for the target failed permanently; nothing was enqueued.
    PreviouslyFailed(T),
    /// The enqueue collided with a dedupe key held by a `Succeeded` or `Canceled` row, so nothing
    /// was enqueued. See
    /// [ensure and dedupe keys](ensure_active_task#ensure-and-dedupe-keys-are-complementary)
    /// for the key lifecycle this indicates.
    DedupeKeyHeld(T),
}

impl<T> EnsuredTask<T> {
    /// Returns the stable lowercase name of the outcome, logged as `outcome`.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Enqueued(_) => "enqueued",
            Self::AlreadyActive(_) => "already_active",
            Self::PreviouslyFailed(_) => "previously_failed",
            Self::DedupeKeyHeld(_) => "dedupe_key_held",
        }
    }

    /// Returns the task row the outcome was decided on.
    pub fn task(&self) -> &T {
        match self {
            Self::Enqueued(task)
            | Self::AlreadyActive(task)
            | Self::PreviouslyFailed(task)
            | Self::DedupeKeyHeld(task) => task,
        }
    }

    /// Consumes the outcome and returns its task row.
    pub fn into_task(self) -> T {
        match self {
            Self::Enqueued(task)
            | Self::AlreadyActive(task)
            | Self::PreviouslyFailed(task)
            | Self::DedupeKeyHeld(task) => task,
        }
    }
}

/// Ensures at most one live task for a target, following the state contract below.
///
/// # State contract
///
/// The product maps its persisted status into [`TaskLifecycleState`] by implementing
/// [`LifecycleTaskRecord`], and Forge owns what each state means for an ensure call:
///
/// | Latest task for the target | Outcome | Wakes consumers |
/// | --- | --- | --- |
/// | `Pending`, `Processing`, `Canceling`, `Retry` | [`EnsuredTask::AlreadyActive`] | yes |
/// | `Failed` | [`EnsuredTask::PreviouslyFailed`] (nothing is enqueued) | no |
/// | none, `Succeeded`, `Canceled` | enqueue, then [`EnsuredTask::Enqueued`] | yes |
///
/// `Failed` is not rebuilt: a deterministic failure (a corrupt source) would otherwise be retried
/// by every request forever. An operator who retries the failed task moves it back to an active
/// state, after which ensure reports `AlreadyActive` again. `Succeeded` and `Canceled` are rebuilt
/// so a target whose artifact was later removed regenerates on the next request.
///
/// `Canceling` is active: the worker still holds the row and may finish, so starting a second
/// task would race it. Products whose state machine has no `Canceling` simply never produce it.
///
/// # Ensure and dedupe keys are complementary
///
/// Ensure is check-then-insert plus state dispatch. Two concurrent first requests can both see
/// "no task" and both enqueue. How that race resolves is the product's choice of insert:
///
/// - **Without a dedupe key**, both inserts succeed and the target gets one redundant task. That
///   is acceptable when the work is idempotent (both tasks write the same immutable object).
/// - **With a dedupe key** ([`aster_forge_utils::idempotency_key::IdempotencyKey`]) in a unique
///   column, the database admits one insert. The losing enqueue must return the row that holds
///   the key as [`TaskEnqueueOutcome::Deduplicated`] instead of an error; ensure then classifies
///   that row with the same matrix, so the race resolves to one `Enqueued` and one
///   `AlreadyActive`.
///
/// A unique index has no state predicate: a terminal row keeps holding its key. If the product
/// does not release the key when a task reaches `Succeeded` or `Canceled` (or `Failed`, before an
/// operator retry), every later enqueue collides with that terminal row. Ensure reports that as
/// [`EnsuredTask::DedupeKeyHeld`] rather than pretending work was enqueued, so the product can
/// see and fix the key lifecycle; it never re-enqueues to work around a held key.
///
/// Product tables, task kinds, display names, dedupe-key naming, payloads, lanes and retry
/// policy stay in the product. Errors from the injected operations are returned unchanged. The
/// outcome is logged at DEBUG with the task's kind, never its dedupe key or target.
///
/// # Operations
///
/// - `find_latest` returns the newest task for the target (the product decides what identifies
///   a target, typically task kind plus display name).
/// - `enqueue` inserts a new task and returns only after the insert is durable, because consumers
///   are woken right after it returns. It reports a dedupe-key collision as
///   [`TaskEnqueueOutcome::Deduplicated`] with the row that holds the key.
/// - `wake` notifies task consumers, for example `|| wakeup.notify()` with a
///   `TaskWakeup` (feature `runtime`). It runs at most once, only for `Enqueued` and
///   `AlreadyActive`, and never when an operation fails.
///
/// # Errors
///
/// Returns the error of `find_latest` or `enqueue` unchanged. `enqueue` is not called when the
/// lookup fails.
pub async fn ensure_active_task<T, Kind, E, Find, FindFuture, Enqueue, EnqueueFuture, Wake>(
    find_latest: Find,
    enqueue: Enqueue,
    wake: Wake,
) -> Result<EnsuredTask<T>, E>
where
    T: LifecycleTaskRecord + TaskRecord<Kind>,
    Kind: std::fmt::Display,
    Find: FnOnce() -> FindFuture,
    FindFuture: Future<Output = Result<Option<T>, E>>,
    Enqueue: FnOnce() -> EnqueueFuture,
    EnqueueFuture: Future<Output = Result<TaskEnqueueOutcome<T>, E>>,
    Wake: FnOnce(),
{
    let ensured = decide_ensured_task(find_latest, enqueue, wake).await?;
    aster_forge_logging::debug!(
        task_kind = %ensured.task().kind(),
        outcome = ensured.as_str(),
        "active task ensured"
    );
    Ok(ensured)
}

pub(crate) async fn decide_ensured_task<T, E, Find, FindFuture, Enqueue, EnqueueFuture, Wake>(
    find_latest: Find,
    enqueue: Enqueue,
    wake: Wake,
) -> Result<EnsuredTask<T>, E>
where
    T: LifecycleTaskRecord,
    Find: FnOnce() -> FindFuture,
    FindFuture: Future<Output = Result<Option<T>, E>>,
    Enqueue: FnOnce() -> EnqueueFuture,
    EnqueueFuture: Future<Output = Result<TaskEnqueueOutcome<T>, E>>,
    Wake: FnOnce(),
{
    if let Some(latest) = find_latest().await? {
        match latest.lifecycle_state().disposition() {
            Disposition::Active => {
                wake();
                return Ok(EnsuredTask::AlreadyActive(latest));
            }
            Disposition::Failed => return Ok(EnsuredTask::PreviouslyFailed(latest)),
            Disposition::Rebuildable => {}
        }
    }
    let outcome = match enqueue().await? {
        TaskEnqueueOutcome::Inserted(task) => EnsuredTask::Enqueued(task),
        TaskEnqueueOutcome::Deduplicated(holder) => match holder.lifecycle_state().disposition() {
            Disposition::Active => EnsuredTask::AlreadyActive(holder),
            Disposition::Failed => return Ok(EnsuredTask::PreviouslyFailed(holder)),
            Disposition::Rebuildable => return Ok(EnsuredTask::DedupeKeyHeld(holder)),
        },
    };
    wake();
    Ok(outcome)
}

/// What an existing task means for a new ensure request.
enum Disposition {
    Active,
    Failed,
    Rebuildable,
}

impl TaskLifecycleState {
    const fn disposition(self) -> Disposition {
        match self {
            Self::Pending | Self::Processing | Self::Canceling | Self::Retry => Disposition::Active,
            Self::Failed => Disposition::Failed,
            Self::Succeeded | Self::Canceled => Disposition::Rebuildable,
        }
    }
}

#[cfg(test)]
mod tests;
