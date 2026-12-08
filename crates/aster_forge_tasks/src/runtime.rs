//! Runtime worker loops for background task systems.
//!
//! This module contains the product-neutral runtime mechanics shared by services that run
//! background work: a shutdown-aware task container, periodic worker loops, panic recovery for one
//! recorded iteration, jittered sleep calculation, and the adaptive idle backoff used by database
//! dispatchers. Product crates keep ownership of their task names, runtime configuration, outcome
//! records, wakeup sources, and persistence layer by passing small closures into these helpers.

use std::any::Any;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::time::{Duration, Instant};

use aster_forge_db::clock::{Clock, WaitBound};
use aster_forge_logging::{FailureEdge, Instrument};
use aster_forge_utils::numbers::duration_to_u64_millis_saturating;
use chrono::{DateTime, Utc};
use futures::FutureExt;
use rand::RngExt;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

/// Default grace period used when shutting down background workers.
pub const BACKGROUND_TASK_SHUTDOWN_GRACE: Duration = Duration::from_secs(30);
/// Minimum backoff used after a dispatch iteration returns an error.
pub const BACKGROUND_TASK_DISPATCH_ERROR_BACKOFF_CAP: Duration = Duration::from_secs(5);

/// Reason a dispatch loop is about to run an iteration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackgroundTaskDispatchTrigger {
    /// Initial run immediately after worker startup.
    Startup,
    /// Regular timer-based polling.
    Timer,
    /// Product wakeup signal, usually emitted after enqueueing a task.
    Wakeup,
}

impl BackgroundTaskDispatchTrigger {
    /// Returns the stable lowercase name logged as `trigger`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Startup => "startup",
            Self::Timer => "timer",
            Self::Wakeup => "wakeup",
        }
    }
}

/// Activity summary returned by one dispatch iteration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackgroundTaskDispatchIteration {
    has_activity: bool,
    failed: bool,
}

impl BackgroundTaskDispatchIteration {
    /// Creates an idle dispatch iteration.
    #[must_use]
    pub const fn idle() -> Self {
        Self {
            has_activity: false,
            failed: false,
        }
    }

    /// Creates a dispatch iteration that claimed or completed work.
    #[must_use]
    pub const fn active() -> Self {
        Self {
            has_activity: true,
            failed: false,
        }
    }

    /// Creates a dispatch iteration that failed.
    #[must_use]
    pub const fn failed() -> Self {
        Self {
            has_activity: false,
            failed: true,
        }
    }

    /// Returns whether the iteration performed task work.
    #[must_use]
    pub const fn has_activity(self) -> bool {
        self.has_activity
    }

    /// Returns whether the iteration failed.
    #[must_use]
    pub const fn failed_to_dispatch(self) -> bool {
        self.failed
    }

    /// Returns the stable lowercase name logged as the iteration's `outcome`: `"failed"`,
    /// `"active"` or `"idle"`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        if self.failed {
            "failed"
        } else if self.has_activity {
            "active"
        } else {
            "idle"
        }
    }
}

/// Adaptive idle backoff for background task dispatch workers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackgroundTaskDispatchBackoff {
    idle_interval: Duration,
    last_error: bool,
}

impl BackgroundTaskDispatchBackoff {
    /// Creates a dispatch backoff state using the current runtime intervals.
    #[must_use]
    pub fn new(base_interval: Duration, max_interval: Duration) -> Self {
        Self {
            idle_interval: effective_dispatch_base_interval(base_interval, max_interval),
            last_error: false,
        }
    }

    /// Returns the sleep duration for the next dispatch loop wait.
    #[must_use]
    pub fn sleep_duration(&self, base_interval: Duration, max_interval: Duration) -> Duration {
        let base_interval = effective_dispatch_base_interval(base_interval, max_interval);
        let max_interval = effective_dispatch_max_interval(base_interval, max_interval);
        if self.last_error {
            return base_interval.max(BACKGROUND_TASK_DISPATCH_ERROR_BACKOFF_CAP);
        }
        self.idle_interval.max(base_interval).min(max_interval)
    }

    /// Records the last dispatch iteration and updates the idle/error backoff state.
    pub fn record_iteration(
        &mut self,
        trigger: BackgroundTaskDispatchTrigger,
        iteration: BackgroundTaskDispatchIteration,
        base_interval: Duration,
        max_interval: Duration,
    ) {
        let base_interval = effective_dispatch_base_interval(base_interval, max_interval);
        let max_interval = effective_dispatch_max_interval(base_interval, max_interval);
        if iteration.failed {
            self.idle_interval = base_interval;
            self.last_error = true;
            return;
        }
        if iteration.has_activity || matches!(trigger, BackgroundTaskDispatchTrigger::Wakeup) {
            self.idle_interval = base_interval;
            self.last_error = false;
            return;
        }
        self.idle_interval = self
            .idle_interval
            .max(base_interval)
            .saturating_mul(2)
            .min(max_interval);
        self.last_error = false;
    }
}

/// Shutdown-aware collection of spawned background workers.
pub struct BackgroundTasks {
    shutdown_token: CancellationToken,
    handles: JoinSet<()>,
    shutdown_grace: Duration,
}

impl BackgroundTasks {
    /// Overrides the enclosing join budget, including any consumer drain/cancellation stages.
    #[must_use]
    pub fn with_shutdown_grace(mut self, grace: Duration) -> Self {
        self.shutdown_grace = grace;
        self
    }
    /// Creates a task collection with a fresh shutdown token and the default shutdown grace.
    #[must_use]
    pub fn new() -> Self {
        Self::with_shutdown_token(CancellationToken::new())
    }

    /// Creates a task collection using an externally owned shutdown token.
    #[must_use]
    pub fn with_shutdown_token(shutdown_token: CancellationToken) -> Self {
        Self::with_shutdown_token_and_grace(shutdown_token, BACKGROUND_TASK_SHUTDOWN_GRACE)
    }

    /// Creates a task collection using an externally owned token and custom shutdown grace.
    #[must_use]
    pub fn with_shutdown_token_and_grace(
        shutdown_token: CancellationToken,
        shutdown_grace: Duration,
    ) -> Self {
        Self {
            shutdown_token,
            handles: JoinSet::new(),
            shutdown_grace,
        }
    }

    /// Returns a clone of the shutdown token observed by all workers in this collection.
    #[must_use]
    pub fn shutdown_token(&self) -> CancellationToken {
        self.shutdown_token.clone()
    }

    /// Spawns a worker into the collection.
    pub fn push<F>(&mut self, task: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.handles.spawn(task);
    }

    /// Requests shutdown, waits for cooperative exit, and aborts remaining workers after grace.
    pub async fn shutdown(self) {
        let BackgroundTasks {
            shutdown_token,
            mut handles,
            shutdown_grace,
        } = self;
        shutdown_token.cancel();

        let graceful_shutdown = async {
            drain_task_handles(&mut handles).await;
        };
        if tokio::time::timeout(shutdown_grace, graceful_shutdown)
            .await
            .is_err()
        {
            let aborted = handles.len();
            handles.abort_all();
            aster_forge_logging::warn!(
                aborted,
                grace_ms = duration_to_u64_millis_saturating(shutdown_grace),
                "background tasks did not stop before the shutdown grace period; aborting remaining workers"
            );
            drain_task_handles(&mut handles).await;
        }
    }
}

/// Drains the join set, logging workers that exited by panic.
///
/// Cancellation is an expected outcome once `abort_all` has run, so only
/// panics are reported. Returns how many workers panicked.
async fn drain_task_handles(handles: &mut JoinSet<()>) -> usize {
    let mut panicked = 0;
    while let Some(result) = handles.join_next().await {
        match result {
            Err(error) if error.is_panic() => {
                panicked += 1;
                aster_forge_logging::error!(
                    error = &error as &dyn std::error::Error,
                    "background task worker panicked"
                );
            }
            Ok(()) | Err(_) => {}
        }
    }
    panicked
}

impl Default for BackgroundTasks {
    fn default() -> Self {
        Self::new()
    }
}

/// Runs a singleton background task group behind a Forge runtime lease.
///
/// This helper keeps the repeated product glue in one place: acquire a
/// process-level singleton lease, start a [`BackgroundTasks`] group with the
/// lease-scoped shutdown token, and shut that group down when the lease is lost,
/// its local deadline passes, or the process is terminating. The start closure
/// also receives the acquisition's [`aster_forge_runtime::RuntimeLeaseFence`]
/// for workers that guard destructive writes with it. Products still own the
/// lease id, lease store, worker list, and runtime owner id.
pub async fn run_leased_background_tasks<Store, StartFn>(
    store: Store,
    config: aster_forge_runtime::RuntimeLeaseConfig,
    shutdown_token: CancellationToken,
    start_background_tasks: StartFn,
) where
    Store: aster_forge_runtime::RuntimeLeaseStore,
    StartFn:
        FnMut(CancellationToken, aster_forge_runtime::RuntimeLeaseFence) -> BackgroundTasks + Send,
{
    aster_forge_runtime::run_runtime_lease_supervisor(
        store,
        config,
        shutdown_token,
        start_background_tasks,
        |background_tasks| async move {
            background_tasks.shutdown().await;
        },
    )
    .await;
}

/// Product callbacks used by panic-protected recorded task iterations.
pub struct RecordedTaskHooks<TaskFn, PanicFn, RecordFn> {
    /// Runs the product task body.
    pub task_fn: TaskFn,
    /// Converts a panic payload message into the product's runtime outcome type.
    pub panic_outcome: PanicFn,
    /// Persists or observes one runtime task outcome.
    pub record_outcome: RecordFn,
}

impl<TaskFn, PanicFn, RecordFn> RecordedTaskHooks<TaskFn, PanicFn, RecordFn> {
    /// Creates recorded task hooks from product callbacks.
    pub const fn new(task_fn: TaskFn, panic_outcome: PanicFn, record_outcome: RecordFn) -> Self {
        Self {
            task_fn,
            panic_outcome,
            record_outcome,
        }
    }
}

/// Configuration for one periodic runtime task worker.
pub struct PeriodicTask<Name, State, IntervalFn, TaskFn, PanicFn, RecordFn> {
    /// Product task identifier.
    pub name: Name,
    /// Stable task name used in tracing spans.
    pub task_name: &'static str,
    /// Reads the latest product-configured interval.
    pub interval_fn: IntervalFn,
    /// Optional upper bound for positive jitter.
    pub jitter_cap: Option<Duration>,
    /// Shared shutdown token.
    pub shutdown_token: CancellationToken,
    /// Product runtime state passed to callbacks.
    pub state: State,
    /// The product's clock (the one handle it also sets on `ForgeReady`), which dates each
    /// iteration's start and finish.
    pub clock: Clock,
    /// Product callbacks for execution, panic conversion, and recording.
    pub hooks: RecordedTaskHooks<TaskFn, PanicFn, RecordFn>,
}

/// Runs a periodic task until shutdown.
///
/// The first iteration runs immediately unless the token is already cancelled. Each later
/// iteration sleeps using the latest product-provided interval and optional jitter cap. Panics in
/// one iteration are converted into a product outcome through `panic_outcome` and then recorded by
/// `record_outcome`; they do not kill the worker loop.
pub async fn run_periodic_task<
    Name,
    State,
    IntervalFn,
    TaskFn,
    TaskFut,
    PanicFn,
    RecordFn,
    RecordFut,
    Outcome,
>(
    task: PeriodicTask<Name, State, IntervalFn, TaskFn, PanicFn, RecordFn>,
) where
    Name: Copy + Send + 'static,
    State: Clone + Send + Sync + 'static,
    IntervalFn: Fn(&State) -> Duration + Send + Sync + 'static,
    TaskFn: Fn(State) -> TaskFut + Send + Sync + 'static,
    TaskFut: Future<Output = Outcome> + Send,
    PanicFn: Fn(String) -> Outcome + Send + Sync + 'static,
    RecordFn:
        Fn(State, Name, DateTime<Utc>, DateTime<Utc>, Outcome) -> RecordFut + Send + Sync + 'static,
    RecordFut: Future<Output = ()> + Send,
    Outcome: Send + 'static,
{
    let PeriodicTask {
        name,
        task_name,
        interval_fn,
        jitter_cap,
        shutdown_token,
        state,
        clock,
        hooks,
    } = task;
    let RecordedTaskHooks {
        task_fn,
        panic_outcome,
        record_outcome,
    } = hooks;

    if shutdown_token.is_cancelled() {
        return;
    }
    // One failure run per task: an unreadable clock stays unreadable across iterations.
    let clock_failures = FailureEdge::new();
    run_recorded_task_iteration(
        name,
        task_name,
        state.clone(),
        &task_fn,
        &panic_outcome,
        &record_outcome,
        &clock,
        &clock_failures,
    )
    .await;

    loop {
        let sleep_duration = periodic_sleep_duration(interval_fn(&state), jitter_cap);
        tokio::select! {
            biased;
            () = shutdown_token.cancelled() => break,
            () = tokio::time::sleep(sleep_duration) => {}
        }

        if shutdown_token.is_cancelled() {
            break;
        }

        run_recorded_task_iteration(
            name,
            task_name,
            state.clone(),
            &task_fn,
            &panic_outcome,
            &record_outcome,
            &clock,
            &clock_failures,
        )
        .await;
    }
}

/// Runs one panic-protected task iteration and records its outcome, with its start and finish as
/// `clock` reads them: measurements of when the body ran, taken with no lock before them
/// ([`WaitBound::NoLock`]). A reading no backend stores (a misconfigured host clock) is logged,
/// edge-triggered on `clock_failures` (one per task loop: WARN at the first, DEBUG while it lasts,
/// INFO once readable again), and the outcome is not recorded; the iteration itself still runs.
/// The iteration runs inside a `periodic_task` span named by `task_name`.
pub async fn run_recorded_task_iteration<
    Name,
    State,
    TaskFn,
    TaskFut,
    PanicFn,
    RecordFn,
    RecordFut,
    Outcome,
>(
    name: Name,
    task_name: &'static str,
    state: State,
    task_fn: &TaskFn,
    panic_outcome: &PanicFn,
    record_outcome: &RecordFn,
    clock: &Clock,
    clock_failures: &FailureEdge,
) where
    Name: Copy + Send + 'static,
    State: Clone + Send + Sync + 'static,
    TaskFn: Fn(State) -> TaskFut + Send + Sync + 'static,
    TaskFut: Future<Output = Outcome> + Send,
    PanicFn: Fn(String) -> Outcome + Send + Sync + 'static,
    RecordFn:
        Fn(State, Name, DateTime<Utc>, DateTime<Utc>, Outcome) -> RecordFut + Send + Sync + 'static,
    RecordFut: Future<Output = ()> + Send,
    Outcome: Send + 'static,
{
    async {
        let started_at = measured(clock, clock_failures, "start");
        let started = Instant::now();
        let (outcome, result) = match AssertUnwindSafe(task_fn(state.clone()))
            .catch_unwind()
            .await
        {
            Ok(outcome) => (outcome, "completed"),
            Err(panic) => {
                let panic_message = panic_payload_message(&panic);
                aster_forge_logging::error!("background task panicked");
                (panic_outcome(panic_message), "panicked")
            }
        };
        let finished_at = measured(clock, clock_failures, "finish");
        aster_forge_logging::debug!(
            outcome = result,
            elapsed_ms = duration_to_u64_millis_saturating(started.elapsed()),
            "periodic task iteration finished"
        );

        if let (Some(started_at), Some(finished_at)) = (started_at, finished_at) {
            record_outcome(state, name, started_at, finished_at, outcome).await;
        }
    }
    .instrument(aster_forge_logging::span!(
        INFO,
        "periodic_task",
        task = task_name
    ))
    .await;
}

/// Runs a wakeable dispatch loop with adaptive idle backoff.
///
/// Product crates provide the wakeup future and one dispatch iteration closure. The iteration
/// closure is responsible for claim/execute logic, panic recovery if desired, metrics, and
/// persistence of runtime task history.
pub async fn run_dispatch_worker<State, BaseFn, MaxFn, WakeFn, WakeFut, DispatchFn, DispatchFut>(
    task_name: &'static str,
    shutdown_token: CancellationToken,
    state: State,
    base_interval_fn: BaseFn,
    max_interval_fn: MaxFn,
    wakeup: WakeFn,
    dispatch_iteration: DispatchFn,
) where
    State: Clone + Send + Sync + 'static,
    BaseFn: Fn(&State) -> Duration + Send + Sync + 'static,
    MaxFn: Fn(&State) -> Duration + Send + Sync + 'static,
    WakeFn: Fn(State) -> WakeFut + Send + Sync + 'static,
    WakeFut: Future<Output = ()> + Send,
    DispatchFn: Fn(State, CancellationToken) -> DispatchFut + Send + Sync + 'static,
    DispatchFut: Future<Output = BackgroundTaskDispatchIteration> + Send,
{
    let mut backoff =
        BackgroundTaskDispatchBackoff::new(base_interval_fn(&state), max_interval_fn(&state));
    if shutdown_token.is_cancelled() {
        return;
    }
    let iteration = run_dispatch_iteration(
        task_name,
        dispatch_iteration(state.clone(), shutdown_token.clone()),
    )
    .await;
    backoff.record_iteration(
        BackgroundTaskDispatchTrigger::Startup,
        iteration,
        base_interval_fn(&state),
        max_interval_fn(&state),
    );

    loop {
        let sleep_duration =
            backoff.sleep_duration(base_interval_fn(&state), max_interval_fn(&state));
        let trigger = tokio::select! {
            biased;
            () = shutdown_token.cancelled() => break,
            () = wakeup(state.clone()) => BackgroundTaskDispatchTrigger::Wakeup,
            () = tokio::time::sleep(sleep_duration) => BackgroundTaskDispatchTrigger::Timer,
        };

        if shutdown_token.is_cancelled() {
            break;
        }

        let iteration = run_dispatch_iteration(
            task_name,
            dispatch_iteration(state.clone(), shutdown_token.clone()),
        )
        .await;
        backoff.record_iteration(
            trigger,
            iteration,
            base_interval_fn(&state),
            max_interval_fn(&state),
        );
    }
}

/// Runs one dispatch iteration inside its `periodic_task` span and logs how it ended.
async fn run_dispatch_iteration(
    task_name: &'static str,
    iteration: impl Future<Output = BackgroundTaskDispatchIteration>,
) -> BackgroundTaskDispatchIteration {
    async {
        let started = Instant::now();
        let iteration = iteration.await;
        let elapsed_ms = duration_to_u64_millis_saturating(started.elapsed());
        // An idle poll repeats every interval: TRACE (#294 P6).
        if iteration.has_activity() || iteration.failed_to_dispatch() {
            aster_forge_logging::debug!(
                outcome = iteration.as_str(),
                elapsed_ms,
                "periodic task iteration finished"
            );
        } else {
            aster_forge_logging::trace!(
                outcome = iteration.as_str(),
                elapsed_ms,
                "periodic task iteration finished"
            );
        }
        iteration
    }
    .instrument(aster_forge_logging::span!(
        INFO,
        "periodic_task",
        task = task_name
    ))
    .await
}

/// Returns a periodic delay with bounded positive jitter.
///
/// A zero base interval would hot-spin the runner loop — and, for scheduled
/// tasks, the database — so it is raised to the same one-second floor the
/// dispatch worker enforces in [`effective_dispatch_base_interval`]. Non-zero
/// sub-second intervals pass through untouched: they are a deliberate caller
/// choice (fast tests, high-frequency in-memory polls), not the accident this
/// floor guards against.
#[must_use]
pub fn periodic_sleep_duration(base_interval: Duration, jitter_cap: Option<Duration>) -> Duration {
    let base_interval = if base_interval.is_zero() {
        Duration::from_secs(1)
    } else {
        base_interval
    };

    let Some(jitter_cap) = jitter_cap else {
        return base_interval;
    };

    let max_jitter_ms = effective_jitter_cap(base_interval, jitter_cap).as_millis();
    if max_jitter_ms == 0 {
        return base_interval;
    }

    let max_jitter_ms = u128_to_u64_saturating(max_jitter_ms.min(u128::from(u64::MAX)));
    let jitter_ms = rand::rng().random_range(0..=max_jitter_ms);
    base_interval.saturating_add(Duration::from_millis(jitter_ms))
}

/// Returns the effective jitter cap for one periodic interval.
#[must_use]
pub fn effective_jitter_cap(base_interval: Duration, jitter_cap: Duration) -> Duration {
    let bounded_ms =
        u128_to_u64_saturating(base_interval.as_millis().min(u128::from(u64::MAX))) / 10;
    jitter_cap.min(Duration::from_millis(bounded_ms))
}

/// Returns the effective dispatch base interval, enforcing a one-second minimum.
#[must_use]
pub fn effective_dispatch_base_interval(
    base_interval: Duration,
    _max_interval: Duration,
) -> Duration {
    if base_interval.is_zero() {
        return Duration::from_secs(1);
    }
    base_interval
}

/// Returns the effective maximum dispatch interval.
#[must_use]
pub fn effective_dispatch_max_interval(
    base_interval: Duration,
    max_interval: Duration,
) -> Duration {
    max_interval.max(base_interval)
}

pub(crate) fn panic_payload_message(panic: &Box<dyn Any + Send>) -> String {
    if let Some(message) = panic.downcast_ref::<&str>() {
        (*message).to_string()
    } else if let Some(message) = panic.downcast_ref::<String>() {
        message.clone()
    } else {
        "unknown panic payload".to_string()
    }
}

fn u128_to_u64_saturating(value: u128) -> u64 {
    u64::try_from(value).unwrap_or(u64::MAX)
}

/// A body's start or finish as `clock` reads it, with no lock before the reading; `None` when the
/// host clock reads outside the stored range (the outcome then goes unrecorded rather than
/// recorded with an invented time). Logged edge-triggered on `failures`: WARN at the first
/// unreadable reading of a run, DEBUG while it lasts, INFO at the first readable one after it.
pub(crate) fn measured(
    clock: &Clock,
    failures: &FailureEdge,
    which: &'static str,
) -> Option<DateTime<Utc>> {
    match clock.now_unlocked(WaitBound::NoLock) {
        Ok(reading) => {
            if failures.recovered() {
                aster_forge_logging::info!(which, "background task time readable again");
            }
            Some(reading)
        }
        Err(problem) => {
            if failures.failed() {
                aster_forge_logging::warn!(
                    which,
                    error = &problem as &dyn std::error::Error,
                    "background task time unreadable; its outcome is not recorded"
                );
            } else {
                aster_forge_logging::debug!(
                    which,
                    error = &problem as &dyn std::error::Error,
                    "background task time unreadable; its outcome is not recorded"
                );
            }
            None
        }
    }
}

#[cfg(test)]
mod tests;
