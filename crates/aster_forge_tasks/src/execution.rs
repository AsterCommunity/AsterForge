//! Claimed task execution lifecycle helpers.
//!
//! Product crates still own task rows, repositories, task bodies, error presentation, retention
//! policy, metrics labels, and wakeup signals. This module owns the stable execution lifecycle
//! around those product hooks: start a lease-bound context, run a heartbeat worker, ignore stale
//! workers after lease-control failures, decide whether an ordinary task error should retry or
//! permanently fail, and aggregate the resulting dispatch counters. Keeping this flow in Forge
//! makes product task systems smaller while preserving the product-owned persistence boundary.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use aster_forge_utils::time::Clock;
use chrono::{DateTime, Utc};
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

use crate::{
    TaskDispatchOutcome, TaskExecutionContext, TaskHeartbeatStore, TaskLease, TaskRecord,
    TaskRetryClass, run_claimed_task_batch, spawn_task_heartbeat_with_interval,
    stop_task_heartbeat,
};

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
        tracing::debug!(
            outcome,
            elapsed_seconds = self.started.elapsed().as_secs_f64(),
            "task execution finished"
        );
    }
}
impl Drop for ExecutionObservation {
    fn drop(&mut self) {
        if !self.finished {
            tracing::warn!(
                outcome = "dropped",
                elapsed_seconds = self.started.elapsed().as_secs_f64(),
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

/// Failure update passed to product storage after a task exhausts automatic retry.
pub struct TaskPermanentFailure<'a> {
    /// Attempt count to persist for the just-finished execution.
    pub attempt_count: i32,
    /// Truncated/storable error string.
    pub storage_error: &'a str,
    /// Human-facing error string used for product step details; never logged by Forge.
    pub display_error: &'a str,
    /// Serialized task steps after marking the active step failed, if available.
    pub failed_steps_json: Option<&'a str>,
    /// Whether a later manual retry should be allowed.
    pub failure_can_retry: bool,
    /// Timestamp when the failure is recorded.
    pub finished_at: DateTime<Utc>,
}

/// Retry update passed to product storage after an automatically retryable failure.
pub struct TaskRetryUpdate<'a> {
    /// Attempt count to persist for the just-finished execution.
    pub attempt_count: i32,
    /// Timestamp when the next automatic retry should become due.
    pub retry_at: DateTime<Utc>,
    /// Truncated/storable error string.
    pub storage_error: &'a str,
    /// Human-facing error string used for product step details; never logged by Forge.
    pub display_error: &'a str,
    /// Serialized task steps after marking the active step failed, if available.
    pub failed_steps_json: Option<&'a str>,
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

    /// Builds serialized task steps for a failed task, if the product has step state.
    async fn failed_steps_json(&self, task: &Task, display_error: &str) -> Option<String>;

    /// Marks the claimed task permanently failed.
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

    /// Marks the claimed task retryable at a future timestamp.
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

/// Configuration for the shared claimed-task execution lifecycle.
#[derive(Clone)]
pub struct ClaimedTaskExecutionConfig<LeaseExpiresFn, RetryDelayFn> {
    /// In-memory timeout used by task code to stop unsafe stale workers.
    pub renewal_timeout: Duration,
    /// Interval used by the heartbeat worker.
    pub heartbeat_interval: Duration,
    /// Computes the persisted lease expiry for heartbeat writes.
    pub lease_expires_at: LeaseExpiresFn,
    /// Computes automatic retry delay in seconds from the new attempt count.
    pub retry_delay_secs: RetryDelayFn,
    /// The product's clock: it dates heartbeats, retry times and permanent failures.
    pub clock: Arc<dyn Clock>,
}

impl<LeaseExpiresFn, RetryDelayFn> std::fmt::Debug
    for ClaimedTaskExecutionConfig<LeaseExpiresFn, RetryDelayFn>
{
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ClaimedTaskExecutionConfig")
            .field("renewal_timeout", &self.renewal_timeout)
            .field("heartbeat_interval", &self.heartbeat_interval)
            .finish_non_exhaustive()
    }
}

/// Runs a claimed task batch using the shared lifecycle and aggregates counters.
///
/// # Errors
///
/// Returns a store error when claimed-task processing or outcome persistence fails.
pub async fn run_claimed_task_batch_with_store<
    Store,
    Task,
    Kind,
    SortKey,
    SortFn,
    LeaseExpiresFn,
    RetryDelayFn,
>(
    store: Store,
    claimed_tasks: Vec<(Task, TaskLease)>,
    sort_key: SortFn,
    shutdown_token: CancellationToken,
    config: ClaimedTaskExecutionConfig<LeaseExpiresFn, RetryDelayFn>,
) -> std::result::Result<crate::DispatchStats, Store::Error>
where
    Store: ClaimedTaskExecutionStore<Task, Kind> + 'static,
    Task: ExecutableTaskRecord<Kind> + Clone + Send + Sync + 'static,
    Kind: Copy + std::fmt::Display + Send + Sync + 'static,
    SortKey: Ord,
    SortFn: FnMut(&(Task, TaskLease)) -> SortKey,
    LeaseExpiresFn: Fn(DateTime<Utc>) -> DateTime<Utc> + Copy + Send + Sync + 'static,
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
pub async fn process_claimed_task<Store, Task, Kind, LeaseExpiresFn, RetryDelayFn>(
    store: Store,
    task: Task,
    lease: TaskLease,
    shutdown_token: CancellationToken,
    config: ClaimedTaskExecutionConfig<LeaseExpiresFn, RetryDelayFn>,
) -> std::result::Result<TaskDispatchOutcome, Store::Error>
where
    Store: ClaimedTaskExecutionStore<Task, Kind> + 'static,
    Task: ExecutableTaskRecord<Kind> + Send + Sync + 'static,
    Kind: Copy + std::fmt::Display + Send + Sync + 'static,
    LeaseExpiresFn: Fn(DateTime<Utc>) -> DateTime<Utc> + Copy + Send + Sync + 'static,
    RetryDelayFn: Fn(i32) -> i64 + Copy + Send + Sync + 'static,
{
    let span = tracing::info_span!("task_execution", task_id = task.id(), kind = %task.kind(), processing_token = lease.processing_token);
    async move {
        let mut observation = ExecutionObservation::new();
        let context = TaskExecutionContext::new(lease, config.renewal_timeout, shutdown_token);
        let lease_guard = context.lease_guard().clone();
        let heartbeat_stop = CancellationToken::new();
        let heartbeat_handle = spawn_task_heartbeat_with_interval(
            store.clone(),
            lease_guard.clone(),
            heartbeat_stop.clone(),
            config.heartbeat_interval,
            config.lease_expires_at,
            config.clock.clone(),
        );
        let heartbeat_cancel_guard = heartbeat_stop.clone().drop_guard();

        // Keep renewal alive through all result/control I/O. Always stop and join it on errors too.
        let result = async {
            if task.cancellation_requested() {
                return Ok(cancellation_outcome(&store, &task, lease)
                    .await?
                    .unwrap_or_default());
            }
            let task_result = match context.ensure_active() {
                Ok(()) => {
                    tracing::debug!("task handler started");
                    let started = std::time::Instant::now();
                    let result = store.process_task(&task, context).await;
                    tracing::debug!(
                        elapsed_seconds = started.elapsed().as_secs_f64(),
                        outcome = if result.is_ok() { "returned" } else { "error" },
                        "task handler finished"
                    );
                    result
                }
                Err(error) => Err(Store::Error::from(error)),
            };
            complete_claimed_task(
                &store,
                &task,
                lease,
                task_result,
                config.retry_delay_secs,
                &*config.clock,
            )
            .await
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
async fn complete_claimed_task<Store, Task, Kind, RetryDelayFn>(
    store: &Store,
    task: &Task,
    lease: TaskLease,
    task_result: std::result::Result<(), Store::Error>,
    retry_delay_secs: RetryDelayFn,
    clock: &dyn Clock,
) -> std::result::Result<TaskDispatchOutcome, Store::Error>
where
    Store: ClaimedTaskExecutionStore<Task, Kind>,
    Task: ExecutableTaskRecord<Kind>,
    Kind: Copy + std::fmt::Display,
    RetryDelayFn: Fn(i32) -> i64,
{
    if let Some(outcome) = cancellation_outcome(store, task, lease).await? {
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
            let reason = if store.is_worker_shutdown_requested_error(&error) {
                "shutdown"
            } else if store.is_cancellation_requested_error(&error) {
                "cancellation"
            } else if store.is_lease_renewal_timed_out_error(&error) {
                "renewal_timeout"
            } else {
                "lease_lost"
            };
            tracing::info!(
                reason,
                task_id = task.id(),
                processing_token = lease.processing_token,
                "background task worker stopped before completion; skipping stale completion"
            );
            Ok(cancellation_outcome(store, task, lease)
                .await?
                .unwrap_or_default())
        }
        Err(error) => {
            let attempt_count = task.attempt_count().saturating_add(1);
            let storage_error = store.storage_error(&error);
            let display_error = store.display_error(&storage_error);
            let failed_steps_json = store.failed_steps_json(task, &display_error).await;
            let retry_class = store.retry_class(task, &error);
            let should_auto_retry =
                retry_class.should_auto_retry() && attempt_count < task.max_attempts();

            if should_auto_retry {
                let retry_at = retry_at(clock.now(), retry_delay_secs(attempt_count));
                let retried = store
                    .mark_task_retry(
                        task,
                        lease,
                        TaskRetryUpdate {
                            attempt_count,
                            retry_at,
                            storage_error: &storage_error,
                            display_error: &display_error,
                            failed_steps_json: failed_steps_json.as_deref(),
                        },
                    )
                    .await?;
                if !retried {
                    tracing::info!(
                        task_id = task.id(),
                        processing_token = lease.processing_token,
                        "background task lease moved before retry state update; ignoring stale worker"
                    );
                    return Ok(cancellation_outcome(store, task, lease)
                        .await?
                        .unwrap_or_default());
                }

                tracing::warn!(
                    task_id = task.id(),
                    kind = %task.kind(),
                    attempt_count,
                    retry_at = %retry_at,
                    error_kind = "handler_error",
                    "background task failed; scheduled retry"
                );
                store.wake_dispatcher();
                store.record_task_transition(task, "retry");
                Ok(TaskDispatchOutcome::retried())
            } else {
                let finished_at = clock.now();
                let failed = store
                    .mark_task_failed(
                        task,
                        lease,
                        TaskPermanentFailure {
                            attempt_count,
                            storage_error: &storage_error,
                            display_error: &display_error,
                            failed_steps_json: failed_steps_json.as_deref(),
                            failure_can_retry: retry_class.can_manual_retry(),
                            finished_at,
                        },
                    )
                    .await?;
                if !failed {
                    tracing::info!(
                        task_id = task.id(),
                        processing_token = lease.processing_token,
                        "background task lease moved before failure state update; ignoring stale worker"
                    );
                    return Ok(cancellation_outcome(store, task, lease)
                        .await?
                        .unwrap_or_default());
                }

                tracing::warn!(
                    task_id = task.id(),
                    kind = %task.kind(),
                    attempt_count,
                    error_kind = "handler_error",
                    "background task permanently failed"
                );
                store.record_task_transition(task, "failed");
                Ok(TaskDispatchOutcome::failed())
            }
        }
    }
}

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

/// Converts an operation into a boxed future.
pub fn boxed_task_future<'a, T, Error, Fut>(future: Fut) -> crate::TaskProcessFuture<'a, Error>
where
    Fut: Future<Output = std::result::Result<T, Error>> + Send + 'a,
    Error: Send + 'a,
{
    Box::pin(async move {
        future.await?;
        Ok(())
    })
}

/// `now + delay_secs`, the time an automatic retry is due. The delay comes from the product's
/// function, so it is not trusted: a negative delay retries at once (never before `now`), and a
/// delay past chrono's range saturates to [`DateTime::<Utc>::MAX_UTC`] like a lease expiry,
/// instead of panicking inside chrono's `+`.
fn retry_at(now: DateTime<Utc>, delay_secs: i64) -> DateTime<Utc> {
    chrono::TimeDelta::try_seconds(delay_secs.max(0))
        .and_then(|delay| now.checked_add_signed(delay))
        .unwrap_or(DateTime::<Utc>::MAX_UTC)
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use chrono::{DateTime, Utc};
    use tokio_util::sync::CancellationToken;

    use super::{
        ClaimedTaskExecutionConfig, ClaimedTaskExecutionStore, ExecutableTaskRecord,
        TaskPermanentFailure, TaskRetryUpdate, process_claimed_task, retry_at,
        run_claimed_task_batch_with_store,
    };
    use crate::{
        DispatchStats, TaskCoreError, TaskExecutionContext, TaskHeartbeatStore, TaskLease,
        TaskRecord, TaskRetryClass, default_task_retry_delay_secs, task_lease_expires_at,
    };

    /// A product's retry delay is not trusted: negative retries now, out of range saturates,
    /// and nothing panics inside chrono's operators (#219).
    #[test]
    fn retry_at_never_panics_and_never_schedules_before_now() {
        let now = DateTime::<Utc>::from_timestamp(1_800_000_000, 0).unwrap();
        assert_eq!(retry_at(now, 5), now + chrono::TimeDelta::seconds(5));
        assert_eq!(retry_at(now, 0), now);
        assert_eq!(retry_at(now, -30), now);
        assert_eq!(retry_at(now, i64::MIN), now);
        assert_eq!(retry_at(now, i64::MAX), DateTime::<Utc>::MAX_UTC);
        assert_eq!(
            retry_at(DateTime::<Utc>::MAX_UTC, 1),
            DateTime::<Utc>::MAX_UTC
        );
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum TestKind {
        Example,
    }

    impl std::fmt::Display for TestKind {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("example")
        }
    }

    #[derive(Debug, Clone)]
    struct TestTask {
        id: i64,
        attempt_count: i32,
        max_attempts: i32,
        order: i32,
        cancel_requested: bool,
    }

    impl TaskRecord<TestKind> for TestTask {
        fn id(&self) -> i64 {
            self.id
        }

        fn kind(&self) -> TestKind {
            TestKind::Example
        }

        fn payload_json(&self) -> &'static str {
            "{}"
        }

        fn result_json(&self) -> Option<&str> {
            None
        }
    }

    impl ExecutableTaskRecord<TestKind> for TestTask {
        fn cancellation_requested(&self) -> bool {
            self.cancel_requested
        }
        fn attempt_count(&self) -> i32 {
            self.attempt_count
        }

        fn max_attempts(&self) -> i32 {
            self.max_attempts
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
    enum TestError {
        #[error("{0}")]
        Core(#[from] TaskCoreError),
        #[error("{0}")]
        Business(String),
    }

    #[derive(Debug, Default, Clone, Copy)]
    enum OutcomeWrite {
        #[default]
        Commit,
        Stale,
        Cancel,
    }

    #[derive(Debug, Default)]
    struct StoreState {
        process_results: VecDeque<std::result::Result<(), TestError>>,
        process_gate: Option<Arc<tokio::sync::Notify>>,
        cancellation_gate: Option<Arc<tokio::sync::Notify>>,
        cancellation_checks: usize,
        success_confirmation: Option<std::result::Result<bool, TestError>>,
        heartbeat_touches: usize,
        failed: usize,
        retried: usize,
        released: usize,
        cancel_requested: bool,
        canceled: usize,
        retry_write: OutcomeWrite,
        failed_write: OutcomeWrite,
        wakes: usize,
        transitions: Vec<&'static str>,
        processed_order: Vec<i64>,
        last_failed_steps: Option<String>,
    }

    #[derive(Clone)]
    struct TestStore {
        state: Arc<Mutex<StoreState>>,
    }

    impl TestStore {
        fn with_results(results: Vec<std::result::Result<(), TestError>>) -> Self {
            Self {
                state: Arc::new(Mutex::new(StoreState {
                    process_results: results.into(),
                    ..StoreState::default()
                })),
            }
        }

        fn state(&self) -> std::sync::MutexGuard<'_, StoreState> {
            self.state.lock().expect("store state should lock")
        }
    }

    #[async_trait::async_trait]
    impl TaskHeartbeatStore for TestStore {
        type Error = TestError;

        async fn touch_task_heartbeat(
            &self,
            _lease: TaskLease,
            _now: DateTime<Utc>,
            _lease_expires_at: DateTime<Utc>,
        ) -> std::result::Result<crate::TaskHeartbeatOutcome, Self::Error> {
            self.state().heartbeat_touches += 1;
            Ok(crate::TaskHeartbeatOutcome::Renewed)
        }
    }

    #[async_trait::async_trait]
    impl ClaimedTaskExecutionStore<TestTask, TestKind> for TestStore {
        async fn confirm_task_succeeded(
            &self,
            _: &TestTask,
            _: TaskLease,
        ) -> std::result::Result<bool, Self::Error> {
            let state = self.state();
            match &state.success_confirmation {
                Some(value) => value.clone(),
                None => Ok(true),
            }
        }

        fn is_cancellation_requested_error(&self, error: &Self::Error) -> bool {
            matches!(error,TestError::Core(error) if error.is_task_cancellation_requested())
        }
        async fn cancel_task_if_requested(
            &self,
            _: &TestTask,
            _: TaskLease,
        ) -> std::result::Result<bool, Self::Error> {
            let gate = {
                let mut state = self.state();
                state.cancellation_checks += 1;
                state.cancellation_gate.clone()
            };
            if let Some(gate) = gate {
                gate.notified().await;
            }
            let mut state = self.state();
            if state.cancel_requested {
                state.cancel_requested = false;
                state.canceled += 1;
                Ok(true)
            } else {
                Ok(false)
            }
        }

        async fn process_task(
            &self,
            task: &TestTask,
            context: TaskExecutionContext,
        ) -> std::result::Result<(), Self::Error> {
            let (gate, result) = {
                let mut state = self.state();
                state.processed_order.push(task.id);
                (
                    state.process_gate.clone(),
                    state.process_results.pop_front().unwrap_or(Ok(())),
                )
            };
            if let Some(gate) = gate {
                gate.notified().await;
                context.ensure_active()?;
            }
            result
        }

        fn is_lease_lost_error(&self, error: &Self::Error) -> bool {
            matches!(error, TestError::Core(error) if error.is_task_lease_lost())
        }

        fn is_lease_renewal_timed_out_error(&self, error: &Self::Error) -> bool {
            matches!(error, TestError::Core(error) if error.is_task_lease_renewal_timed_out())
        }

        fn is_worker_shutdown_requested_error(&self, error: &Self::Error) -> bool {
            matches!(error, TestError::Core(error) if error.is_task_worker_shutdown_requested())
        }

        fn retry_class(&self, _task: &TestTask, error: &Self::Error) -> TaskRetryClass {
            match error {
                TestError::Business(message) if message == "never" => TaskRetryClass::Never,
                _ => TaskRetryClass::Auto,
            }
        }

        fn storage_error(&self, error: &Self::Error) -> String {
            error.to_string()
        }

        fn display_error(&self, storage_error: &str) -> String {
            storage_error.to_string()
        }

        async fn failed_steps_json(&self, _task: &TestTask, display_error: &str) -> Option<String> {
            Some(format!("failed:{display_error}"))
        }

        async fn mark_task_failed(
            &self,
            _task: &TestTask,
            _lease: TaskLease,
            failure: TaskPermanentFailure<'_>,
        ) -> std::result::Result<bool, Self::Error> {
            let mut state = self.state();
            match state.failed_write {
                OutcomeWrite::Stale => return Ok(false),
                OutcomeWrite::Cancel => {
                    state.cancel_requested = true;
                    return Ok(false);
                }
                OutcomeWrite::Commit => {}
            }
            // Dated by the injected clock.
            assert_eq!(failure.finished_at, test_start());
            state.failed += 1;
            state.last_failed_steps = failure.failed_steps_json.map(str::to_string);
            Ok(true)
        }

        async fn mark_task_retry(
            &self,
            _task: &TestTask,
            _lease: TaskLease,
            retry: TaskRetryUpdate<'_>,
        ) -> std::result::Result<bool, Self::Error> {
            // Dated by the injected clock, plus the product's delay for the new attempt count.
            assert_eq!(
                retry.retry_at,
                retry_at(
                    test_start(),
                    default_task_retry_delay_secs(retry.attempt_count)
                )
            );
            let mut state = self.state();
            match state.retry_write {
                OutcomeWrite::Cancel => {
                    state.cancel_requested = true;
                    Ok(false)
                }
                OutcomeWrite::Stale => Ok(false),
                OutcomeWrite::Commit => {
                    state.retried += 1;
                    Ok(true)
                }
            }
        }

        async fn release_task_for_shutdown(
            &self,
            _task: &TestTask,
            _lease: TaskLease,
        ) -> std::result::Result<bool, Self::Error> {
            self.state().released += 1;
            Ok(true)
        }

        fn record_task_transition(&self, _task: &TestTask, status: &'static str) {
            self.state().transitions.push(status);
        }

        fn wake_dispatcher(&self) {
            self.state().wakes += 1;
        }
    }

    type TestExecutionConfig =
        ClaimedTaskExecutionConfig<fn(DateTime<Utc>) -> DateTime<Utc>, fn(i32) -> i64>;

    /// The time the test clock reads.
    fn test_start() -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000, 0).expect("a valid time")
    }

    fn config() -> TestExecutionConfig {
        ClaimedTaskExecutionConfig {
            renewal_timeout: Duration::from_mins(1),
            heartbeat_interval: Duration::from_mins(1),
            lease_expires_at: |now| task_lease_expires_at(now, 60),
            retry_delay_secs: default_task_retry_delay_secs,
            clock: std::sync::Arc::new(aster_forge_utils::time::ManualClock::new(test_start())),
        }
    }

    fn task(id: i64, attempt_count: i32, max_attempts: i32) -> TestTask {
        TestTask {
            id,
            attempt_count,
            max_attempts,
            cancel_requested: false,
            order: i32::try_from(id).expect("test id should fit in i32"),
        }
    }

    #[tokio::test]
    async fn process_claimed_task_records_success() {
        let store = TestStore::with_results(vec![Ok(())]);

        let outcome = process_claimed_task(
            store.clone(),
            task(7, 0, 3),
            TaskLease::new(7, 2),
            CancellationToken::new(),
            config(),
        )
        .await
        .expect("task should succeed");

        assert_eq!(outcome.succeeded, 1);
        assert_eq!(store.state().transitions, vec!["succeeded"]);
    }

    #[tokio::test]
    async fn process_claimed_task_retries_auto_failure_with_budget() {
        let store = TestStore::with_results(vec![Err(TestError::Business("retry".to_string()))]);

        let outcome = process_claimed_task(
            store.clone(),
            task(7, 0, 3),
            TaskLease::new(7, 2),
            CancellationToken::new(),
            config(),
        )
        .await
        .expect("task should retry");

        assert_eq!(outcome.retried, 1);
        let state = store.state();
        assert_eq!(state.retried, 1);
        assert_eq!(state.wakes, 1);
        assert_eq!(state.transitions, vec!["retry"]);
    }

    #[tokio::test]
    async fn process_claimed_task_fails_when_retry_budget_is_exhausted() {
        let store = TestStore::with_results(vec![Err(TestError::Business("retry".to_string()))]);

        let outcome = process_claimed_task(
            store.clone(),
            task(7, 2, 3),
            TaskLease::new(7, 2),
            CancellationToken::new(),
            config(),
        )
        .await
        .expect("task should fail permanently");

        assert_eq!(outcome.failed, 1);
        let state = store.state();
        assert_eq!(state.failed, 1);
        assert_eq!(state.last_failed_steps.as_deref(), Some("failed:retry"));
        assert_eq!(state.transitions, vec!["failed"]);
    }

    #[tokio::test]
    async fn process_claimed_task_releases_shutdown_without_failure() {
        let lease = TaskLease::new(7, 2);
        let store = TestStore::with_results(vec![Err(TestError::Core(
            TaskCoreError::WorkerShutdownRequested {
                task_id: lease.task_id,
                processing_token: lease.processing_token,
            },
        ))]);

        let outcome = process_claimed_task(
            store.clone(),
            task(7, 0, 3),
            lease,
            CancellationToken::new(),
            config(),
        )
        .await
        .expect("shutdown should release");

        assert_eq!(outcome, crate::TaskDispatchOutcome::default());
        let state = store.state();
        assert_eq!(state.released, 1);
        assert_eq!(state.wakes, 1);
        assert_eq!(state.failed, 0);
        assert_eq!(state.retried, 0);
        assert_eq!(state.transitions, [] as [&str; 0]);
    }

    #[tokio::test]
    async fn batch_runner_sorts_and_aggregates_claimed_tasks() {
        let store = TestStore::with_results(vec![Ok(()), Ok(())]);
        let claimed = vec![
            (task(2, 0, 3), TaskLease::new(2, 1)),
            (task(1, 0, 3), TaskLease::new(1, 1)),
        ];

        let stats = run_claimed_task_batch_with_store(
            store.clone(),
            claimed,
            |(task, _)| task.order,
            CancellationToken::new(),
            config(),
        )
        .await
        .expect("batch should succeed");

        assert_eq!(
            stats,
            DispatchStats {
                canceled: 0,
                claimed: 0,
                succeeded: 2,
                retried: 0,
                failed: 0,
            }
        );
        assert_eq!(store.state().processed_order, vec![1, 2]);
    }
    #[tokio::test]
    async fn reclaimed_cancellation_never_runs_the_product_handler() {
        let store = TestStore::with_results(vec![Ok(())]);
        store.state().cancel_requested = true;
        let mut task = task(7, 0, 3);
        task.cancel_requested = true;
        let result = process_claimed_task(
            store.clone(),
            task,
            TaskLease::new(7, 2),
            CancellationToken::new(),
            config(),
        )
        .await
        .unwrap();
        assert_eq!(result.canceled, 1);
        assert_eq!(result.succeeded, 0);
        assert_eq!(store.state().processed_order, [] as [i64; 0]);
        assert_eq!(store.state().canceled, 1);
    }
    #[tokio::test]
    async fn a_cancellation_racing_retry_is_acknowledged_instead_of_requeued() {
        let store = TestStore::with_results(vec![Err(TestError::Business("retry".to_string()))]);
        store.state().retry_write = OutcomeWrite::Cancel;
        let result = process_claimed_task(
            store.clone(),
            task(7, 0, 3),
            TaskLease::new(7, 2),
            CancellationToken::new(),
            config(),
        )
        .await
        .unwrap();
        assert_eq!(result.canceled, 1);
        assert_eq!(result.retried, 0);
        assert_eq!(store.state().retried, 0);
        assert_eq!(store.state().transitions, vec!["canceled"]);
    }
    #[tokio::test]
    async fn a_persisted_user_cancel_wins_over_process_shutdown() {
        let store = TestStore::with_results(vec![Ok(())]);
        store.state().cancel_requested = true;
        let stop = CancellationToken::new();
        stop.cancel();
        let result = process_claimed_task(
            store.clone(),
            task(7, 0, 3),
            TaskLease::new(7, 2),
            stop,
            config(),
        )
        .await
        .unwrap();
        assert_eq!(result.canceled, 1);
        assert_eq!(store.state().released, 0);
        assert_eq!(store.state().processed_order, [] as [i64; 0]);
    }

    #[tokio::test]
    async fn cancellation_control_error_is_counted_as_canceled() {
        let store = TestStore::with_results(vec![Err(TestError::Core(
            TaskCoreError::CancellationRequested {
                task_id: 7,
                processing_token: 2,
            },
        ))]);
        store.state().cancel_requested = true;
        let result = process_claimed_task(
            store.clone(),
            task(7, 0, 3),
            TaskLease::new(7, 2),
            CancellationToken::new(),
            config(),
        )
        .await
        .unwrap();
        assert_eq!(result.canceled, 1);
        assert_eq!(result.succeeded, 0);
        assert_eq!(store.state().canceled, 1);
        assert_eq!(store.state().transitions, vec!["canceled"]);
    }

    #[tokio::test]
    async fn stale_cancellation_control_error_does_not_claim_a_cancel_transition() {
        let store = TestStore::with_results(vec![Err(TestError::Core(
            TaskCoreError::CancellationRequested {
                task_id: 7,
                processing_token: 2,
            },
        ))]);
        let result = process_claimed_task(
            store.clone(),
            task(7, 0, 3),
            TaskLease::new(7, 2),
            CancellationToken::new(),
            config(),
        )
        .await
        .unwrap();
        assert_eq!(result, crate::TaskDispatchOutcome::default());
        assert_eq!(store.state().canceled, 0);
        assert_eq!(store.state().transitions, [] as [&str; 0]);
    }

    #[tokio::test]
    async fn retry_and_failure_cas_conflicts_ignore_a_stale_worker() {
        let retry = TestStore::with_results(vec![Err(TestError::Business("retry".to_string()))]);
        retry.state().retry_write = OutcomeWrite::Stale;
        let result = process_claimed_task(
            retry.clone(),
            task(7, 0, 3),
            TaskLease::new(7, 2),
            CancellationToken::new(),
            config(),
        )
        .await
        .unwrap();
        assert_eq!(result, crate::TaskDispatchOutcome::default());
        assert_eq!(retry.state().retried, 0);
        assert_eq!(retry.state().transitions, [] as [&str; 0]);

        let failed = TestStore::with_results(vec![Err(TestError::Business("never".to_string()))]);
        failed.state().failed_write = OutcomeWrite::Stale;
        let result = process_claimed_task(
            failed.clone(),
            task(7, 2, 3),
            TaskLease::new(7, 2),
            CancellationToken::new(),
            config(),
        )
        .await
        .unwrap();
        assert_eq!(result, crate::TaskDispatchOutcome::default());
        assert_eq!(failed.state().failed, 0);
        assert_eq!(failed.state().transitions, [] as [&str; 0]);
    }
    #[tokio::test(start_paused = true)]
    async fn heartbeats_renew_a_handler_waiting_longer_than_its_original_lease() {
        let store = TestStore::with_results(vec![Ok(())]);
        let gate = Arc::new(tokio::sync::Notify::new());
        store.state().process_gate = Some(gate.clone());
        let mut configuration = config();
        configuration.heartbeat_interval = Duration::from_millis(10);
        configuration.renewal_timeout = Duration::from_millis(30);
        let worker = tokio::spawn(process_claimed_task(
            store.clone(),
            task(7, 0, 3),
            TaskLease::new(7, 2),
            CancellationToken::new(),
            configuration,
        ));
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(store.state().heartbeat_touches >= 8);
        assert!(!worker.is_finished());
        gate.notify_one();
        assert_eq!(worker.await.unwrap().unwrap().succeeded, 1);
        let touches = store.state().heartbeat_touches;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            store.state().heartbeat_touches,
            touches,
            "execution completion must join heartbeat before return"
        );
    }
    #[tokio::test]
    async fn permanent_failure_racing_a_cancellation_acknowledges_without_failure() {
        let store = TestStore::with_results(vec![Err(TestError::Business("never".to_string()))]);
        store.state().failed_write = OutcomeWrite::Cancel;
        let result = process_claimed_task(
            store.clone(),
            task(7, 0, 3),
            TaskLease::new(7, 2),
            CancellationToken::new(),
            config(),
        )
        .await
        .unwrap();
        assert_eq!(result.canceled, 1);
        assert_eq!(result.failed, 0);
        assert_eq!(store.state().failed, 0);
        assert_eq!(store.state().transitions, vec!["canceled"]);
    }
    #[tokio::test(start_paused = true)]
    async fn cancellation_ack_wait_keeps_heartbeats_alive_and_rejects_stale_success() {
        let store = TestStore::with_results(vec![Ok(())]);
        let gate = Arc::new(tokio::sync::Notify::new());
        store.state().cancellation_gate = Some(gate.clone());
        let mut configuration = config();
        configuration.heartbeat_interval = Duration::from_millis(10);
        configuration.renewal_timeout = Duration::from_millis(30);
        let worker = tokio::spawn(process_claimed_task(
            store.clone(),
            task(7, 0, 3),
            TaskLease::new(7, 2),
            CancellationToken::new(),
            configuration,
        ));
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(store.state().cancellation_checks, 1);
        assert!(
            store.state().heartbeat_touches >= 8,
            "heartbeat must continue while cancel acknowledgement is pending"
        );
        assert!(!worker.is_finished());
        // Model a takeover detected by the authoritative terminal-state/token read.
        store.state().success_confirmation = Some(Ok(false));
        store.state().cancellation_gate = None;
        gate.notify_one();
        assert_eq!(
            worker.await.unwrap().unwrap(),
            crate::TaskDispatchOutcome::default()
        );
        assert_eq!(store.state().transitions, [] as [&str; 0]);
        let touches = store.state().heartbeat_touches;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(store.state().heartbeat_touches, touches);
    }

    #[tokio::test(start_paused = true)]
    async fn success_confirmation_failure_joins_heartbeat_without_reporting_success() {
        let store = TestStore::with_results(vec![Ok(())]);
        let expected = TestError::Business("confirmation unavailable".to_string());
        store.state().success_confirmation = Some(Err(expected.clone()));
        assert_eq!(
            process_claimed_task(
                store.clone(),
                task(7, 0, 3),
                TaskLease::new(7, 2),
                CancellationToken::new(),
                config()
            )
            .await
            .unwrap_err(),
            expected
        );
        assert_eq!(store.state().transitions, [] as [&str; 0]);
        let touches = store.state().heartbeat_touches;
        tokio::time::sleep(Duration::from_mins(2)).await;
        assert_eq!(store.state().heartbeat_touches, touches);
    }
}
