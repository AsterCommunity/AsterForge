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
                panicked = usize::saturating_add(panicked, 1);
                // The payload is the worker's text, maybe a product's: DEBUG only, escaped.
                aster_forge_logging::debug!(
                    task_id = %error.id(),
                    error = ?aster_forge_logging::EscapedChain::new(&error),
                    "background task worker panic payload"
                );
                aster_forge_logging::error!(
                    task_id = %error.id(),
                    error_kind = "panic",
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
#[expect(
    clippy::future_not_send,
    reason = "generic: the future is `Send` when the product's types and callbacks are, which the caller chooses"
)]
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
    if shutdown_token.is_cancelled() {
        return;
    }
    // One failure run per task: an unreadable clock stays unreadable across iterations.
    let clock_failures = FailureEdge::new();
    run_recorded_task_iteration(
        name,
        task_name,
        state.clone(),
        &hooks,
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
            &hooks,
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
#[expect(
    clippy::future_not_send,
    reason = "generic: the future is `Send` when the product's types and callbacks are, which the caller chooses"
)]
pub(crate) async fn run_recorded_task_iteration<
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
    hooks: &RecordedTaskHooks<TaskFn, PanicFn, RecordFn>,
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
        let (outcome, result) = match AssertUnwindSafe((hooks.task_fn)(state.clone()))
            .catch_unwind()
            .await
        {
            Ok(outcome) => (outcome, "completed"),
            Err(panic) => {
                let panic_message = panic_payload_message(&panic);
                aster_forge_logging::error!("background task panicked");
                ((hooks.panic_outcome)(panic_message), "panicked")
            }
        };
        let finished_at = measured(clock, clock_failures, "finish");
        aster_forge_logging::debug!(
            outcome = result,
            elapsed_ms = duration_to_u64_millis_saturating(started.elapsed()),
            "periodic task iteration finished"
        );

        if let (Some(started_at), Some(finished_at)) = (started_at, finished_at) {
            (hooks.record_outcome)(state, name, started_at, finished_at, outcome).await;
        }
    }
    .instrument(aster_forge_logging::span!(
        INFO,
        "periodic_task",
        task = task_name
    ))
    .await;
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
pub(crate) fn periodic_sleep_duration(
    base_interval: Duration,
    jitter_cap: Option<Duration>,
) -> Duration {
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
pub(crate) fn effective_jitter_cap(base_interval: Duration, jitter_cap: Duration) -> Duration {
    let bounded_ms =
        u128_to_u64_saturating(base_interval.as_millis().min(u128::from(u64::MAX))) / 10;
    jitter_cap.min(Duration::from_millis(bounded_ms))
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
            if failures.recovered() == aster_forge_logging::Recovery::RunEnded {
                aster_forge_logging::info!(which, "background task time readable again");
            }
            Some(reading)
        }
        Err(problem) => {
            if failures.failed() == aster_forge_logging::FailureRun::Started {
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
