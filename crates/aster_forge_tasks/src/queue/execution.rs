//! Claimed task execution lifecycle helpers.
//!
//! Product crates still own task rows, repositories, task bodies, error presentation, retention
//! policy, metrics labels, and wakeup signals. This module owns the stable execution lifecycle
//! around those product hooks: start a lease-bound context, run a heartbeat worker, ignore stale
//! workers after lease-control failures, decide whether an ordinary task error should retry or
//! permanently fail, and aggregate the resulting dispatch counters. Keeping this flow in Forge
//! makes product task systems smaller while preserving the product-owned persistence boundary.

use std::time::Duration;

use aster_forge_logging::Instrument;
use aster_forge_utils::numbers::duration_to_u64_millis_saturating;
use aster_forge_utils::time::LATEST_STORABLE;
use chrono::{DateTime, Utc};
use tokio_util::sync::CancellationToken;

#[cfg(any(test, feature = "test-support"))]
use crate::queue::dispatch::run_claimed_task_batch;
use crate::queue::heartbeat::stop_task_heartbeat;
use crate::{
    LeaseTtl, TaskCoreError, TaskDispatchOutcome, TaskExecutionContext, TaskHeartbeatStore,
    TaskLease, TaskRecord, TaskRetryClass, spawn_task_heartbeat_with_interval,
};

tokio::task_local! {
    /// How long a claimed task waited between its claim and the start of its execution, in
    /// milliseconds. Forge's consumer sets it around the product's `execute`, so the
    /// `task_execution` span that [`process_claimed_task`] opens there can carry it.
    static QUEUE_DELAY_MS: u64;
}

/// Runs `future` (a product's execution of one claimed task) with its queue delay, which the
/// `task_execution` span inside it records as `queue_delay_ms`.
#[cfg(feature = "runtime-component")]
pub(crate) async fn with_queue_delay<F: std::future::Future>(
    queue_delay_ms: u64,
    future: F,
) -> F::Output {
    QUEUE_DELAY_MS.scope(queue_delay_ms, future).await
}

/// A persisted attempt count as the `u32` the `attempt` and `max_attempts` fields carry; a
/// negative count (a corrupt row) logs as 0.
fn attempt_field(count: i32) -> u32 {
    u32::try_from(count).unwrap_or(0)
}

struct ExecutionObservation {
    started: std::time::Instant,
    finished: bool,
}
impl ExecutionObservation {
    fn new() -> Self {
        Self {
            started: std::time::Instant::now(),
            finished: false,
        }
    }
    fn finish(&mut self, outcome: &'static str) {
        self.finished = true;
        aster_forge_logging::debug!(
            outcome,
            elapsed_ms = duration_to_u64_millis_saturating(self.started.elapsed()),
            "task execution finished"
        );
    }
}
impl Drop for ExecutionObservation {
    fn drop(&mut self) {
        if !self.finished {
            aster_forge_logging::warn!(
                outcome = "dropped",
                elapsed_ms = duration_to_u64_millis_saturating(self.started.elapsed()),
                "task execution dropped; durable outcome unknown"
            );
        }
    }
}

/// Minimal read-only view required to execute a claimed task.
pub trait ExecutableTaskRecord<Kind>: TaskRecord<Kind> {
    /// Whether a reclaimed snapshot is awaiting cancellation acknowledgement.
    fn cancellation_requested(&self) -> bool;
    /// Number of attempts already persisted before the current execution.
    fn attempt_count(&self) -> i32;

    /// Maximum number of attempts allowed for automatic retry.
    fn max_attempts(&self) -> i32;
}

/// Failure update passed to product storage after a task exhausts automatic retry. It carries no
/// time: the store reads its own clock once, after its locks, and that one reading dates the
/// failure (`finished_at`, `updated_at`, a retention expiry) and the failed step (#404).
pub struct TaskPermanentFailure<'a> {
    /// Attempt count to persist for the just-finished execution.
    pub attempt_count: i32,
    /// Truncated/storable error string.
    pub storage_error: &'a str,
    /// Human-facing error string for the product's step details (`mark_active_step_failed`);
    /// never logged by Forge.
    pub display_error: &'a str,
    /// Whether a later manual retry should be allowed.
    pub failure_can_retry: bool,
}

/// Retry update passed to product storage after an automatically retryable failure. It carries
/// the delay, not a time: the store reads its own clock once, after its locks, and dates the
/// retry ([`Self::retry_at`]), `updated_at` and the failed step from that reading (#404).
pub struct TaskRetryUpdate<'a> {
    /// Attempt count to persist for the just-finished execution.
    pub attempt_count: i32,
    /// How long after the store's reading the next automatic retry becomes due.
    pub retry_delay: Duration,
    /// Truncated/storable error string.
    pub storage_error: &'a str,
    /// Human-facing error string for the product's step details (`mark_active_step_failed`);
    /// never logged by Forge.
    pub display_error: &'a str,
}

impl TaskRetryUpdate<'_> {
    /// The time the retry is due when the store read `now`: `now` plus [`Self::retry_delay`],
    /// capped at [`LATEST_STORABLE`] so every backend stores it.
    #[must_use]
    pub fn retry_at(&self, now: DateTime<Utc>) -> DateTime<Utc> {
        chrono::TimeDelta::from_std(self.retry_delay)
            .ok()
            .and_then(|delay| now.checked_add_signed(delay))
            .unwrap_or(LATEST_STORABLE)
            .min(LATEST_STORABLE)
    }
}

/// Product hooks required by the shared claimed-task execution lifecycle.
#[async_trait::async_trait]
pub trait ClaimedTaskExecutionStore<Task, Kind>: TaskHeartbeatStore + Clone + Send + Sync {
    /// Runs the product task body.
    async fn process_task(
        &self,
        task: &Task,
        context: TaskExecutionContext,
    ) -> std::result::Result<(), Self::Error>;

    /// Confirms durable success for this exact task and processing token using authoritative
    /// storage. A terminal success is valid even if heartbeats no longer renew Processing rows.
    ///
    /// `true` is final: the runtime asks this first when the handler returned `Ok`, and checks
    /// [`Self::cancel_task_if_requested`] only after `false` (#449). So the same statement must
    /// exclude a persisted cancellation request: a request that committed before the success must
    /// make it `false`. One status column does that when the success is written only over the
    /// executing state (never over a requested cancellation) and a request is refused once the
    /// task succeeded. A store that keeps the request apart from the status must check both here.
    async fn confirm_task_succeeded(
        &self,
        task: &Task,
        lease: TaskLease,
    ) -> std::result::Result<bool, Self::Error>;

    /// Returns whether an error means the current worker has lost its persisted lease.
    fn is_lease_lost_error(&self, error: &Self::Error) -> bool;

    /// Returns whether an error means heartbeat renewal exceeded the in-memory safety deadline.
    fn is_lease_renewal_timed_out_error(&self, error: &Self::Error) -> bool;

    /// Returns whether an error means cooperative shutdown should release the current lease.
    fn is_worker_shutdown_requested_error(&self, error: &Self::Error) -> bool;

    /// Distinguishes user cancellation from worker shutdown and lease loss.
    fn is_cancellation_requested_error(&self, error: &Self::Error) -> bool;
    /// Atomically acknowledges a request only for this task's current processing token.
    async fn cancel_task_if_requested(
        &self,
        task: &Task,
        lease: TaskLease,
    ) -> std::result::Result<bool, Self::Error>;

    /// Classifies an ordinary task failure for retry behavior.
    fn retry_class(&self, task: &Task, error: &Self::Error) -> TaskRetryClass;

    /// Converts a task error into the string stored in the task row.
    fn storage_error(&self, error: &Self::Error) -> String;

    /// Converts the stored error string into a human-facing display string.
    fn display_error(&self, storage_error: &str) -> String;

    /// Marks the claimed task permanently failed, dated by one reading of the store's clock taken
    /// after its locks (the failure time, its retention expiry and the failed step).
    ///
    /// The same atomic CAS or transaction must check the task ID, processing token,
    /// executable state, and absence of a persisted cancellation request. Transactions
    /// must serialize against cancellation through row locks or an equivalent mechanism.
    /// A token-only fence or an earlier cancellation read is insufficient. If cancellation committed
    /// first, preserve it and all associated state; do not commit failure or its side effects.
    /// Return `true` only after committing failure, or `false` without changes on cancellation
    /// or a stale lease. On `false`, the runtime calls [`Self::cancel_task_if_requested`]
    /// with the same lease to acknowledge cancellation or ignore a stale worker.
    /// Storage failures must remain `Err`, rather than being reported as a CAS miss.
    async fn mark_task_failed(
        &self,
        task: &Task,
        lease: TaskLease,
        failure: TaskPermanentFailure<'_>,
    ) -> std::result::Result<bool, Self::Error>;

    /// Marks the claimed task retryable after [`TaskRetryUpdate::retry_delay`], dated by one
    /// reading of the store's clock taken after its locks ([`TaskRetryUpdate::retry_at`]).
    ///
    /// Atomically check the task ID, processing token, executable state, and absence of
    /// persisted cancellation in the same CAS or transaction as the retry update. Transactions
    /// must serialize against cancellation through row locks or an equivalent mechanism.
    /// If cancellation committed first, preserve it and do not update attempts, steps,
    /// retry timing, or related product state. Return `true` only after committing retry;
    /// return `false` without changes on cancellation or a stale lease. The runtime then
    /// calls [`Self::cancel_task_if_requested`] with the same lease to distinguish an
    /// acknowledged cancellation from stale work. Propagate storage failures as `Err`.
    async fn mark_task_retry(
        &self,
        task: &Task,
        lease: TaskLease,
        retry: TaskRetryUpdate<'_>,
    ) -> std::result::Result<bool, Self::Error>;

    /// Releases a processing lease during cooperative shutdown.
    ///
    /// Apply the same atomic token/state/cancellation fence as [`Self::mark_task_retry`].
    /// Return `false` without changes when cancellation or another owner won; the runtime
    /// checks [`Self::cancel_task_if_requested`] afterward. A release must not erase a
    /// persisted user cancellation.
    async fn release_task_for_shutdown(
        &self,
        task: &Task,
        lease: TaskLease,
    ) -> std::result::Result<bool, Self::Error>;

    /// Records a product metric or audit hook after a task transition.
    fn record_task_transition(&self, task: &Task, status: &'static str);

    /// Wakes the product dispatcher after retry or shutdown release creates runnable work.
    fn wake_dispatcher(&self);
}

/// Configuration for the shared claimed-task execution lifecycle. It holds no clock: the
/// product's stores date heartbeats, retries and failures from their own clock (#404).
///
/// Built only by [`Self::new`], which refuses a heartbeat that could not renew the lease before
/// the in-memory renewal timeout derived from it.
#[derive(Clone)]
pub struct ClaimedTaskExecutionConfig<RetryDelayFn> {
    heartbeat_interval: Duration,
    lease_ttl: LeaseTtl,
    retry_delay_secs: RetryDelayFn,
}

impl<RetryDelayFn> ClaimedTaskExecutionConfig<RetryDelayFn> {
    /// Heartbeats every `heartbeat_interval` renewing a `lease_ttl` lease, and retries after
    /// `retry_delay_secs(attempt_count)` seconds. The in-memory renewal timeout that stops an
    /// unsafe stale worker is `lease_ttl.renewal_timeout(heartbeat_interval)`
    /// ([`LeaseTtl::renewal_timeout`]).
    ///
    /// # Errors
    ///
    /// [`TaskCoreError::HeartbeatTooSlow`] when the interval is zero, longer than half the lease,
    /// or not shorter than that renewal timeout (the first heartbeat comes one interval after the
    /// task starts, so a slower one would time out a healthy task): heartbeat at most every half
    /// lease.
    pub fn new(
        heartbeat_interval: Duration,
        lease_ttl: LeaseTtl,
        retry_delay_secs: RetryDelayFn,
    ) -> crate::Result<Self> {
        // Both bounds: the renewal timeout has a one-second floor, so a short lease can pass the
        // first check with a heartbeat longer than half of it.
        if heartbeat_interval.is_zero()
            || heartbeat_interval >= lease_ttl.renewal_timeout(heartbeat_interval)
            || heartbeat_interval.saturating_mul(2) > lease_ttl.as_duration()
        {
            return Err(TaskCoreError::HeartbeatTooSlow {
                heartbeat_interval_ms: duration_to_u64_millis_saturating(heartbeat_interval),
                lease_ttl_secs: lease_ttl.as_duration().as_secs(),
            });
        }
        Ok(Self {
            heartbeat_interval,
            lease_ttl,
            retry_delay_secs,
        })
    }
}

impl<RetryDelayFn> std::fmt::Debug for ClaimedTaskExecutionConfig<RetryDelayFn> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ClaimedTaskExecutionConfig")
            .field("heartbeat_interval", &self.heartbeat_interval)
            .field("lease_ttl", &self.lease_ttl)
            .finish_non_exhaustive()
    }
}

/// Test support (feature `test-support`, `[dev-dependencies]` only): runs a claimed task batch
/// through [`process_claimed_task`] and aggregates counters, for a product test that steps its
/// queue pass by pass ([`drain_dispatcher`](crate::drain_dispatcher)). Production runs claimed
/// tasks through a consumer's runner.
///
/// # Errors
///
/// Returns a store error when claimed-task processing or outcome persistence fails.
#[cfg(any(test, feature = "test-support"))]
pub async fn run_claimed_task_batch_with_store<Store, Task, Kind, SortKey, SortFn, RetryDelayFn>(
    store: Store,
    claimed_tasks: Vec<(Task, TaskLease)>,
    sort_key: SortFn,
    shutdown_token: CancellationToken,
    config: ClaimedTaskExecutionConfig<RetryDelayFn>,
) -> std::result::Result<crate::DispatchStats, Store::Error>
where
    Store: ClaimedTaskExecutionStore<Task, Kind> + 'static,
    Task: ExecutableTaskRecord<Kind> + Clone + Send + Sync + 'static,
    Kind: Copy + std::fmt::Display + Send + Sync + 'static,
    SortKey: Ord,
    SortFn: FnMut(&(Task, TaskLease)) -> SortKey,
    RetryDelayFn: Fn(i32) -> i64 + Copy + Send + Sync + 'static,
{
    run_claimed_task_batch(claimed_tasks, sort_key, |(task, lease)| {
        let store = store.clone();
        let shutdown_token = shutdown_token.clone();
        let config = config.clone();
        async move { process_claimed_task(store, task, lease, shutdown_token, config).await }
    })
    .await
}

/// Runs one claimed task through heartbeat, processing, retry, and failure handling.
///
/// # Errors
///
/// Returns a store error when heartbeat, processing, or fenced outcome persistence fails.
pub async fn process_claimed_task<Store, Task, Kind, RetryDelayFn>(
    store: Store,
    task: Task,
    lease: TaskLease,
    shutdown_token: CancellationToken,
    config: ClaimedTaskExecutionConfig<RetryDelayFn>,
) -> std::result::Result<TaskDispatchOutcome, Store::Error>
where
    Store: ClaimedTaskExecutionStore<Task, Kind> + 'static,
    Task: ExecutableTaskRecord<Kind> + Send + Sync + 'static,
    Kind: Copy + std::fmt::Display + Send + Sync + 'static,
    RetryDelayFn: Fn(i32) -> i64 + Copy + Send + Sync + 'static,
{
    let span = aster_forge_logging::span!(
        INFO,
        "task_execution",
        task_id = task.id(),
        task_kind = %task.kind(),
        processing_token = lease.processing_token,
        attempt = attempt_field(task.attempt_count().saturating_add(1)),
        queue_delay_ms = QUEUE_DELAY_MS.try_with(|delay| *delay).ok()
    );
    async move {
        let mut observation = ExecutionObservation::new();
        let context = TaskExecutionContext::new(
            lease,
            config.lease_ttl.renewal_timeout(config.heartbeat_interval),
            shutdown_token,
        );
        let lease_guard = context.lease_guard().clone();
        let heartbeat_stop = CancellationToken::new();
        let heartbeat_handle = spawn_task_heartbeat_with_interval(
            store.clone(),
            lease_guard.clone(),
            heartbeat_stop.clone(),
            config.heartbeat_interval,
            config.lease_ttl,
        );
        let heartbeat_cancel_guard = heartbeat_stop.clone().drop_guard();

        // Keep renewal alive through all result/control I/O. Always stop and join it on errors too.
        let result = async {
            if task.cancellation_requested() {
                aster_forge_logging::debug!(
                    "task cancellation requested before it started; acknowledging it"
                );
                return Ok(cancellation_outcome(&store, &task, lease)
                    .await?
                    .unwrap_or_default());
            }
            let task_result = match context.ensure_active() {
                Ok(()) => {
                    aster_forge_logging::trace!("task handler started");
                    let started = std::time::Instant::now();
                    let result = store.process_task(&task, context).await;
                    aster_forge_logging::debug!(
                        elapsed_ms = duration_to_u64_millis_saturating(started.elapsed()),
                        outcome = if result.is_ok() { "returned" } else { "error" },
                        "task handler finished"
                    );
                    result
                }
                Err(error) => Err(Store::Error::from(error)),
            };
            complete_claimed_task(&store, &task, lease, task_result, config.retry_delay_secs).await
        }
        .await;
        drop(heartbeat_cancel_guard);
        stop_task_heartbeat(heartbeat_stop, heartbeat_handle).await;
        observation.finish(match &result {
            Ok(outcome) if outcome.succeeded > 0 => "succeeded",
            Ok(outcome) if outcome.retried > 0 => "retry",
            Ok(outcome) if outcome.failed > 0 => "failed",
            Ok(outcome) if outcome.canceled > 0 => "canceled",
            Ok(_) => "no_transition",
            Err(_) => "control_error",
        });
        result
    }
    .instrument(span)
    .await
}

#[expect(
    clippy::too_many_lines,
    reason = "Heartbeat shutdown, lease fencing, retry, and permanent failure form one claimed-task state transition."
)]
#[expect(
    clippy::future_not_send,
    reason = "generic: the future is `Send` when the product's types and callbacks are, which the caller chooses"
)]
async fn complete_claimed_task<Store, Task, Kind, RetryDelayFn>(
    store: &Store,
    task: &Task,
    lease: TaskLease,
    task_result: std::result::Result<(), Store::Error>,
    retry_delay_secs: RetryDelayFn,
) -> std::result::Result<TaskDispatchOutcome, Store::Error>
where
    Store: ClaimedTaskExecutionStore<Task, Kind>,
    Task: ExecutableTaskRecord<Kind>,
    Kind: Copy + std::fmt::Display,
    RetryDelayFn: Fn(i32) -> i64,
{
    // A confirmed success excludes a pending cancellation (`confirm_task_succeeded`), so only the
    // other outcomes look for one first.
    if task_result.is_err()
        && let Some(outcome) = cancellation_outcome(store, task, lease).await?
    {
        return Ok(outcome);
    }

    match task_result {
        Ok(()) => {
            if !store.confirm_task_succeeded(task, lease).await? {
                return Ok(cancellation_outcome(store, task, lease)
                    .await?
                    .unwrap_or_default());
            }
            store.record_task_transition(task, "succeeded");
            Ok(TaskDispatchOutcome::succeeded())
        }
        Err(error)
            if store.is_lease_lost_error(&error)
                || store.is_lease_renewal_timed_out_error(&error)
                || store.is_worker_shutdown_requested_error(&error)
                || store.is_cancellation_requested_error(&error) =>
        {
            if store.is_worker_shutdown_requested_error(&error)
                && store.release_task_for_shutdown(task, lease).await?
            {
                store.wake_dispatcher();
            }
            if store.is_worker_shutdown_requested_error(&error) {
                aster_forge_logging::debug!(
                    reason = "shutdown",
                    "background task worker stopped before completion; skipping stale completion"
                );
            } else if store.is_cancellation_requested_error(&error) {
                aster_forge_logging::debug!(
                    reason = "cancellation",
                    "background task worker stopped before completion; skipping stale completion"
                );
            } else {
                // The lease may already belong to another worker: the task may run twice.
                let reason = if store.is_lease_renewal_timed_out_error(&error) {
                    "renewal_timeout"
                } else {
                    "lease_lost"
                };
                aster_forge_logging::warn!(
                    reason,
                    "background task worker stopped before completion; skipping stale completion"
                );
            }
            Ok(cancellation_outcome(store, task, lease)
                .await?
                .unwrap_or_default())
        }
        Err(error) => {
            let attempt_count = task.attempt_count().saturating_add(1);
            let storage_error = store.storage_error(&error);
            let display_error = store.display_error(&storage_error);
            let retry_class = store.retry_class(task, &error);
            let should_auto_retry =
                retry_class.should_auto_retry() && attempt_count < task.max_attempts();
            // `attempt` is on the `task_execution` span.
            let max_attempts = attempt_field(task.max_attempts());

            if should_auto_retry {
                let delay_secs = retry_delay_secs(attempt_count);
                aster_forge_logging::debug!(
                    decision = "retry",
                    max_attempts,
                    retry_class = retry_class.as_str(),
                    retry_delay_ms = retry_delay_ms(delay_secs),
                    "background task failure decided"
                );
                let retried = store
                    .mark_task_retry(
                        task,
                        lease,
                        TaskRetryUpdate {
                            attempt_count,
                            retry_delay: retry_delay(delay_secs),
                            storage_error: &storage_error,
                            display_error: &display_error,
                        },
                    )
                    .await?;
                if !retried {
                    // A cancellation that committed first refuses the update too; only
                    // without one did the lease move after the handler ran.
                    if let Some(canceled) = cancellation_outcome(store, task, lease).await? {
                        return Ok(canceled);
                    }
                    aster_forge_logging::warn!(
                        "background task lease moved before retry state update; ignoring stale worker"
                    );
                    return Ok(TaskDispatchOutcome::default());
                }

                aster_forge_logging::warn!(
                    max_attempts,
                    retry_class = retry_class.as_str(),
                    retry_delay_ms = retry_delay_ms(delay_secs),
                    error_kind = "handler_error",
                    "background task failed; scheduled retry"
                );
                store.wake_dispatcher();
                store.record_task_transition(task, "retry");
                Ok(TaskDispatchOutcome::retried())
            } else {
                aster_forge_logging::debug!(
                    decision = "fail",
                    max_attempts,
                    retry_class = retry_class.as_str(),
                    "background task failure decided"
                );
                let failed = store
                    .mark_task_failed(
                        task,
                        lease,
                        TaskPermanentFailure {
                            attempt_count,
                            storage_error: &storage_error,
                            display_error: &display_error,
                            failure_can_retry: retry_class.can_manual_retry(),
                        },
                    )
                    .await?;
                if !failed {
                    // A cancellation that committed first refuses the update too; only
                    // without one did the lease move after the handler ran.
                    if let Some(canceled) = cancellation_outcome(store, task, lease).await? {
                        return Ok(canceled);
                    }
                    aster_forge_logging::warn!(
                        "background task lease moved before failure state update; ignoring stale worker"
                    );
                    return Ok(TaskDispatchOutcome::default());
                }

                aster_forge_logging::warn!(
                    max_attempts,
                    retry_class = retry_class.as_str(),
                    error_kind = "handler_error",
                    "background task permanently failed"
                );
                store.record_task_transition(task, "failed");
                Ok(TaskDispatchOutcome::failed())
            }
        }
    }
}

#[expect(
    clippy::future_not_send,
    reason = "generic: the future is `Send` when the product's types and callbacks are, which the caller chooses"
)]
async fn cancellation_outcome<Store, Task, Kind>(
    store: &Store,
    task: &Task,
    lease: TaskLease,
) -> std::result::Result<Option<TaskDispatchOutcome>, Store::Error>
where
    Store: ClaimedTaskExecutionStore<Task, Kind>,
{
    if store.cancel_task_if_requested(task, lease).await? {
        store.record_task_transition(task, "canceled");
        Ok(Some(TaskDispatchOutcome::canceled()))
    } else {
        Ok(None)
    }
}

/// A product retry delay in seconds as the `retry_delay_ms` field: a negative delay logs as 0, a
/// huge one saturates.
fn retry_delay_ms(delay_secs: i64) -> u64 {
    u64::try_from(delay_secs.max(0))
        .unwrap_or(0)
        .saturating_mul(1_000)
}

/// A product retry delay in seconds as a [`Duration`]. The delay comes from the product's
/// function, so it is not trusted: a negative delay retries at once (never before the store's
/// reading); [`TaskRetryUpdate::retry_at`] caps a huge one.
fn retry_delay(delay_secs: i64) -> Duration {
    Duration::from_secs(u64::try_from(delay_secs.max(0)).unwrap_or(0))
}

#[cfg(test)]
mod tests;
