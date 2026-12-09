//! Independently running, capacity-bounded consumers for durable task stores.
//!
//! Consumers never acquire a scheduler leader lease. The store atomically claims at most the
//! requested number of tasks, and task execution retains the existing processing-token fences.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use aster_forge_logging::Instrument;
use aster_forge_utils::numbers::duration_to_u64_millis_saturating;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::{
    BackgroundTaskDispatchBackoff, BackgroundTaskDispatchIteration, BackgroundTaskDispatchTrigger,
    DispatchStats, TaskDispatchOutcome,
};

/// Product adapter for one independently consumable task lane.
#[async_trait::async_trait]
pub trait TaskConsumer: Clone + Send + Sync + 'static {
    /// A durably claimed task, including its processing-token lease.
    type Task: Send + 'static;
    /// Product error, mapped at the product persistence/execution boundary.
    type Error: std::fmt::Display + Send;

    /// Current maximum executions owned by this process. Zero pauses acquisition.
    fn concurrency(&self) -> usize;
    /// Maximum idle polling delay. Notifications are an optimization, never a prerequisite.
    fn poll_interval(&self) -> Duration;
    /// Maximum adaptive idle delay; defaults to fixed polling.
    fn idle_max_interval(&self) -> Duration {
        self.poll_interval()
    }
    /// Stable product-defined consumer/lane identity; never a task payload or user value.
    fn name(&self) -> &'static str {
        std::any::type_name::<Self>()
    }
    /// Broadcast enqueue/config signal. Each runner subscribes independently before startup.
    fn wakeup(&self) -> &crate::TaskWakeup;
    /// Bounded error classification for diagnostics; raw Display/Debug is never logged.
    fn error_kind(&self, _error: &Self::Error) -> &'static str {
        "unknown"
    }
    /// Atomically claims no more than `available` tasks, applying any cluster-wide quota.
    async fn claim(&self, available: usize) -> Result<Vec<Self::Task>, Self::Error>;
    /// Executes with heartbeat, fencing, retry and cooperative cancellation.
    async fn execute(
        &self,
        task: Self::Task,
        cancellation: CancellationToken,
    ) -> Result<TaskDispatchOutcome, Self::Error>;
    /// Releases a claimed task whose handler has never started, using its original token fence.
    async fn release_unstarted(&self, task: Self::Task) -> Result<(), Self::Error>;
}

/// Two-stage shutdown budget. Running work drains before cooperative cancellation is requested.
#[derive(Debug, Clone, Copy)]
pub struct TaskConsumerConfig {
    /// Time budget for in-flight work to finish before cancellation is requested.
    pub drain_timeout: Duration,
    /// Time budget for cooperative cancellation to complete after the drain phase.
    pub cancellation_timeout: Duration,
}

impl TaskConsumerConfig {
    fn validate(self) -> crate::Result<()> {
        self.drain_timeout
            .checked_add(self.cancellation_timeout)
            .filter(|budget| *budget <= Duration::from_hours(24))
            .ok_or(crate::TaskCoreError::ShutdownBudgetTooLong { max_hours: 24 })?;
        Ok(())
    }
}

impl aster_forge_config::ValidatableConfig for TaskConsumerConfig {
    fn validate(&self) -> aster_forge_config::Result<()> {
        (*self).validate().map_err(|error| {
            aster_forge_config::ConfigCoreError::invalid_section("task consumer", error)
        })
    }
}

impl Default for TaskConsumerConfig {
    fn default() -> Self {
        Self {
            drain_timeout: Duration::from_secs(20),
            cancellation_timeout: Duration::from_secs(5),
        }
    }
}

#[derive(Default)]
struct ConsumerStatusInner {
    running: AtomicBool,
    initialized: AtomicBool,
    draining: AtomicBool,
    claim_failed: AtomicBool,
    active: AtomicUsize,
}

/// Per-runner liveness/readiness state. Do not share one instance between runners
/// or between a runner and a scheduler. An empty queue is healthy.
#[derive(Clone, Default)]
pub struct TaskRuntimeStatus(Arc<ConsumerStatusInner>);

impl TaskRuntimeStatus {
    /// Local worker liveness, independent from remote-store availability or leader ownership.
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.0.running.load(Ordering::Acquire)
    }
    pub(crate) fn start(&self) -> RunningGuard {
        self.0.running.store(true, Ordering::Release);
        RunningGuard(self.clone())
    }
    pub(crate) fn observe_available(&self, available: bool) {
        self.0.initialized.store(true, Ordering::Release);
        self.0.claim_failed.store(!available, Ordering::Release);
    }

    /// Records a failed claim: `true` when it starts a failure run, logged at WARN (#294 P3);
    /// `false` for a repeat, logged at DEBUG.
    fn record_claim_failure(&self) -> bool {
        !self.0.claim_failed.swap(true, Ordering::AcqRel)
    }

    /// Records a successful claim: `true` when it ends a failure run, logged at INFO.
    fn record_claim_success(&self) -> bool {
        self.0.initialized.store(true, Ordering::Release);
        self.0.claim_failed.swap(false, Ordering::AcqRel)
    }

    /// Reports whether the runner is ready to claim work: running, initialized, not draining,
    /// and without an observed claim failure.
    #[must_use]
    pub fn ready(&self) -> bool {
        self.0.running.load(Ordering::Acquire)
            && self.0.initialized.load(Ordering::Acquire)
            && !self.0.draining.load(Ordering::Acquire)
            && !self.0.claim_failed.load(Ordering::Acquire)
    }

    /// Returns the number of tasks currently executing in this runner.
    #[must_use]
    pub fn active(&self) -> usize {
        self.0.active.load(Ordering::Acquire)
    }
}

pub(crate) struct RunningGuard(TaskRuntimeStatus);
impl Drop for RunningGuard {
    fn drop(&mut self) {
        self.0.0.running.store(false, Ordering::Release);
        self.0.0.active.store(0, Ordering::Release);
    }
}

/// Final statistics. Unknown claim outcomes and abandoned handlers retain their durable leases.
#[derive(Debug, Default)]
pub struct TaskConsumerReport {
    /// Outcome counters for dispatch, execution, and release.
    pub stats: DispatchStats,
    /// Handler executions that returned an error.
    pub execution_errors: usize,
    /// Claim attempts that failed against storage.
    pub claim_errors: usize,
    /// Unstarted-claim releases that failed against storage.
    pub release_errors: usize,
    /// Handlers still executing when shutdown ended; their durable leases are retained.
    pub abandoned: usize,
    /// Claim operations still in flight when shutdown ended.
    pub abandoned_claims: usize,
    /// Unstarted-claim release operations still in flight when shutdown ended.
    pub abandoned_releases: usize,
}

#[derive(Clone, Copy)]
enum ConsumerPhase {
    Running,
    Draining(Instant),
    Cancelling(Instant),
}

impl ConsumerPhase {
    fn deadline(self) -> Option<Instant> {
        match self {
            Self::Running => None,
            Self::Draining(deadline) | Self::Cancelling(deadline) => Some(deadline),
        }
    }
    fn stopping(self) -> bool {
        !matches!(self, Self::Running)
    }
}

struct ClaimBatch<C: TaskConsumer> {
    sequence: u64,
    reserved: usize,
    result: Result<Vec<C::Task>, C::Error>,
}

struct ConsumerRuntime<C: TaskConsumer> {
    consumer: C,
    status: TaskRuntimeStatus,
    config: TaskConsumerConfig,
    phase: ConsumerPhase,
    report: TaskConsumerReport,
    executing: tokio::task::JoinSet<Result<TaskDispatchOutcome, C::Error>>,
    claiming: tokio::task::JoinSet<ClaimBatch<C>>,
    releasing: tokio::task::JoinSet<Result<(), C::Error>>,
    cancellation: CancellationToken,
    next_poll: Instant,
    backoff: BackgroundTaskDispatchBackoff,
    next_trigger: &'static str,
    concurrency: usize,
    claim_sequence: u64,
}

impl<C: TaskConsumer> ConsumerRuntime<C> {
    fn new(consumer: C, status: TaskRuntimeStatus, config: TaskConsumerConfig) -> Self {
        let backoff = BackgroundTaskDispatchBackoff::new(
            consumer.poll_interval(),
            consumer.idle_max_interval(),
        );
        let concurrency = consumer.concurrency();
        Self {
            next_trigger: "startup",
            concurrency,
            claim_sequence: 0,
            consumer,
            status,
            config,
            backoff,
            phase: ConsumerPhase::Running,
            report: TaskConsumerReport::default(),
            executing: tokio::task::JoinSet::new(),
            claiming: tokio::task::JoinSet::new(),
            releasing: tokio::task::JoinSet::new(),
            cancellation: CancellationToken::new(),
            next_poll: Instant::now(),
        }
    }

    fn idle(&self) -> bool {
        self.executing.is_empty() && self.claiming.is_empty() && self.releasing.is_empty()
    }

    fn record_iteration(
        &mut self,
        trigger: BackgroundTaskDispatchTrigger,
        iteration: BackgroundTaskDispatchIteration,
    ) {
        self.backoff.record_iteration(
            trigger,
            iteration,
            self.consumer.poll_interval(),
            self.consumer.idle_max_interval(),
        );
        let delay = self.backoff.sleep_duration(
            self.consumer.poll_interval(),
            self.consumer.idle_max_interval(),
        );
        aster_forge_logging::trace!(
            trigger = trigger.as_str(),
            poll_delay_ms = duration_to_u64_millis_saturating(delay),
            "task consumer next poll"
        );
        self.next_poll = Instant::now() + delay;
        self.next_trigger = "timer";
    }

    fn completed_execution(
        &mut self,
        result: Result<Result<TaskDispatchOutcome, C::Error>, tokio::task::JoinError>,
    ) {
        self.status
            .0
            .active
            .store(self.executing.len(), Ordering::Release);
        match result {
            Ok(Ok(outcome)) => self.report.stats.add_outcome(outcome),
            Ok(Err(error)) => {
                self.report.execution_errors += 1;
                aster_forge_logging::warn!(
                    error_kind = self.consumer.error_kind(&error),
                    "task consumer execution failed"
                );
            }
            Err(error) => {
                self.report.execution_errors += 1;
                aster_forge_logging::error!(
                    error_kind = if error.is_panic() {
                        "panic"
                    } else {
                        "join_canceled"
                    },
                    "task consumer handler failed; its lease will expire"
                );
            }
        }
        self.record_iteration(
            BackgroundTaskDispatchTrigger::Wakeup,
            BackgroundTaskDispatchIteration::active(),
        );
        self.next_poll = Instant::now();
        self.next_trigger = "execution_completed";
    }

    fn completed_claim(
        &mut self,
        result: Result<ClaimBatch<C>, tokio::task::JoinError>,
        stop: &CancellationToken,
    ) {
        let batch = match result {
            Ok(batch) => batch,
            Err(error) => {
                self.failed_claim(if error.is_panic() {
                    "panic"
                } else {
                    "join_canceled"
                });
                return;
            }
        };
        let claim =
            aster_forge_logging::span!(TRACE, "task_claim_result", claim_sequence = batch.sequence);
        let _claim = claim.enter();
        let tasks = match batch.result {
            Ok(tasks) => tasks,
            Err(error) => {
                self.failed_claim(self.consumer.error_kind(&error));
                return;
            }
        };
        let reserved = batch.reserved;
        if self.status.record_claim_success() {
            aster_forge_logging::info!("task consumer claims recovered");
        }
        // Re-read dynamic limits after the I/O completes; a limit may have fallen meanwhile.
        let available = reserved.min(
            self.consumer
                .concurrency()
                .saturating_sub(self.executing.len()),
        );
        let has_work = !tasks.is_empty();
        aster_forge_logging::trace!(
            reserved,
            available,
            claimed = tasks.len(),
            active = self.executing.len(),
            "task consumer claim result"
        );
        for (index, task) in tasks.into_iter().enumerate() {
            let runner = self.consumer.clone();
            if self.phase.stopping() || stop.is_cancelled() || index >= available {
                self.releasing.spawn(
                    async move { runner.release_unstarted(task).await }
                        .in_current_span()
                        .with_current_dispatch(),
                );
            } else {
                let cancellation = self.cancellation.clone();
                let scheduled = Instant::now();
                self.executing.spawn(
                    async move {
                        let queue_delay_ms = duration_to_u64_millis_saturating(scheduled.elapsed());
                        aster_forge_logging::trace!("task consumer execution started");
                        crate::queue::execution::with_queue_delay(
                            queue_delay_ms,
                            runner.execute(task, cancellation),
                        )
                        .await
                    }
                    .in_current_span()
                    .with_current_dispatch(),
                );
                self.report.stats.claimed += 1;
            }
        }
        self.status
            .0
            .active
            .store(self.executing.len(), Ordering::Release);
        self.record_iteration(
            BackgroundTaskDispatchTrigger::Timer,
            if has_work {
                BackgroundTaskDispatchIteration::active()
            } else {
                BackgroundTaskDispatchIteration::idle()
            },
        );
        if has_work
            && !self.phase.stopping()
            && !stop.is_cancelled()
            && self.consumer.concurrency() > self.executing.len()
        {
            self.next_poll = Instant::now();
            self.next_trigger = "capacity_refill";
        }
    }

    fn failed_claim(&mut self, error_kind: &'static str) {
        self.report.claim_errors += 1;
        if self.status.record_claim_failure() {
            aster_forge_logging::warn!(
                error_kind,
                "task consumer claim failed; retrying with backoff"
            );
        } else {
            aster_forge_logging::debug!(
                error_kind,
                "task consumer claim failed; retrying with backoff"
            );
        }
        self.record_iteration(
            BackgroundTaskDispatchTrigger::Timer,
            BackgroundTaskDispatchIteration::failed(),
        );
    }

    fn completed_release(&mut self, result: Result<Result<(), C::Error>, tokio::task::JoinError>) {
        match result {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                self.report.release_errors += 1;
                aster_forge_logging::warn!(
                    error_kind = self.consumer.error_kind(&error),
                    "unstarted task release failed; awaiting lease expiry"
                );
            }
            Err(error) => {
                self.report.release_errors += 1;
                aster_forge_logging::error!(
                    error_kind = if error.is_panic() {
                        "panic"
                    } else {
                        "join_canceled"
                    },
                    "unstarted task release panicked; awaiting lease expiry"
                );
            }
        }
    }

    fn poll(&mut self) {
        let available = self
            .consumer
            .concurrency()
            .saturating_sub(self.executing.len());
        if available > 0 {
            let runner = self.consumer.clone();
            self.claim_sequence = self.claim_sequence.wrapping_add(1);
            let sequence = self.claim_sequence;
            self.claiming.spawn(
                async move {
                    let started = Instant::now();
                    aster_forge_logging::trace!(available, "task consumer claim started");
                    let result = runner.claim(available).await;
                    aster_forge_logging::trace!(
                        available,
                        elapsed_ms = duration_to_u64_millis_saturating(started.elapsed()),
                        outcome = if result.is_ok() { "returned" } else { "error" },
                        "task consumer claim finished"
                    );
                    ClaimBatch {
                        sequence,
                        reserved: available,
                        result,
                    }
                }
                .instrument(aster_forge_logging::span!(
                    TRACE,
                    "task_claim",
                    claim_sequence = self.claim_sequence,
                    trigger = self.next_trigger,
                    available,
                    active = self.executing.len()
                ))
                .with_current_dispatch(),
            );
        } else {
            aster_forge_logging::trace!(
                active = self.executing.len(),
                concurrency = self.consumer.concurrency(),
                reason = "local_capacity",
                "task consumer claim skipped"
            );
            if self.consumer.concurrency() == 0 {
                self.status.observe_available(true);
            }
            self.record_iteration(
                BackgroundTaskDispatchTrigger::Timer,
                BackgroundTaskDispatchIteration::idle(),
            );
        }
    }

    async fn abandon(&mut self) {
        aster_forge_logging::warn!(
            executions = self.executing.len(),
            claims = self.claiming.len(),
            releases = self.releasing.len(),
            "task consumer abandoning work at deadline"
        );
        self.report.abandoned = self.executing.len();
        self.report.abandoned_claims = self.claiming.len();
        self.report.abandoned_releases = self.releasing.len();
        // Abort every group before joining any of them. In particular, execution/heartbeat
        // futures must drop before the product is allowed to close database resources.
        self.executing.abort_all();
        self.claiming.abort_all();
        self.releasing.abort_all();
        self.executing.shutdown().await;
        self.claiming.shutdown().await;
        self.releasing.shutdown().await;
    }
}

/// Runs one lane, replenishing free slots while claim/release I/O and handlers run independently.
///
/// Each runner and scheduler must own a separate `status`; products aggregate role health.
/// Shutdown stops acquisition, waits for owned I/O/work, then requests cooperative cancellation.
/// Work still pending at the final deadline is aborted and joined. Claims with unknown database
/// outcomes retain their leases until expiry; they are never prematurely released.
/// Dropping the runner aborts all owned tasks. Products must keep blocking operations fenced.
///
/// # Errors
/// Rejects a combined shutdown budget over 24 hours before accessing storage. Claim/execution/
/// release failures are reported separately and do not stop unrelated work.
pub async fn run_task_consumer<C: TaskConsumer>(
    consumer: C,
    stop_claiming: CancellationToken,
    config: TaskConsumerConfig,
    status: TaskRuntimeStatus,
) -> crate::Result<TaskConsumerReport> {
    config.validate()?;
    if stop_claiming.is_cancelled() {
        return Ok(TaskConsumerReport::default());
    }
    let mut wakeup = consumer.wakeup().subscribe();
    let span = aster_forge_logging::span!(INFO, "task_consumer", consumer = consumer.name(), consumer_id = %uuid::Uuid::new_v4(), wakeup_id = %consumer.wakeup().id());
    run_consumer_loop(consumer, stop_claiming, config, status, &mut wakeup)
        .instrument(span)
        .await
}

async fn run_consumer_loop<C: TaskConsumer>(
    consumer: C,
    stop_claiming: CancellationToken,
    config: TaskConsumerConfig,
    status: TaskRuntimeStatus,
    wakeup: &mut tokio::sync::watch::Receiver<()>,
) -> crate::Result<TaskConsumerReport> {
    let _running = status.start();
    aster_forge_logging::info!(
        concurrency = consumer.concurrency(),
        "task consumer started"
    );
    let mut runtime = ConsumerRuntime::new(consumer, status, config);
    let _cancel_on_drop = runtime.cancellation.clone().drop_guard();
    loop {
        if runtime.phase.stopping() && runtime.idle() {
            break;
        }
        let concurrency = runtime.consumer.concurrency();
        if concurrency != runtime.concurrency {
            aster_forge_logging::info!(
                previous = runtime.concurrency,
                concurrency,
                "task consumer concurrency changed"
            );
            runtime.concurrency = concurrency;
        }
        let deadline = runtime.phase.deadline();
        tokio::select! {
            biased;
            () = stop_claiming.cancelled(), if !runtime.phase.stopping() => {
                aster_forge_logging::debug!("task consumer draining");
                runtime.status.0.draining.store(true, Ordering::Release);
                runtime.phase = ConsumerPhase::Draining(Instant::now() + runtime.config.drain_timeout);
            }
            () = async {
                if let Some(deadline) = deadline { tokio::time::sleep_until(deadline).await; }
            }, if deadline.is_some() => {
                if matches!(runtime.phase, ConsumerPhase::Draining(_)) {
                    // The drain deadline passed with work still running: handlers are cancelled.
                    aster_forge_logging::warn!(
                        executing = runtime.executing.len(),
                        drain_timeout_ms = duration_to_u64_millis_saturating(runtime.config.drain_timeout),
                        "task consumer drain timed out; cancelling running tasks"
                    );
                    runtime.cancellation.cancel();
                    runtime.phase = ConsumerPhase::Cancelling(Instant::now() + runtime.config.cancellation_timeout);
                } else {
                    runtime.abandon().await;
                    break;
                }
            }
            Some(result) = runtime.executing.join_next(), if !runtime.executing.is_empty() => {
                runtime.completed_execution(result);
            }
            Some(result) = runtime.claiming.join_next(), if !runtime.claiming.is_empty() => {
                runtime.completed_claim(result, &stop_claiming);
            }
            Some(result) = runtime.releasing.join_next(), if !runtime.releasing.is_empty() => {
                runtime.completed_release(result);
            }
            () = tokio::time::sleep_until(runtime.next_poll), if !runtime.phase.stopping() && runtime.claiming.is_empty() => {
                aster_forge_logging::trace!(trigger = runtime.next_trigger, "task consumer polling");
                runtime.poll();
            }
            _ = wakeup.changed(), if !runtime.phase.stopping() && runtime.claiming.is_empty() => {
                aster_forge_logging::trace!(trigger = "notification", "task consumer awakened");
                runtime.record_iteration(BackgroundTaskDispatchTrigger::Wakeup, BackgroundTaskDispatchIteration::idle());
                runtime.next_poll = Instant::now();
                runtime.next_trigger = "notification";
            }
        }
    }
    aster_forge_logging::info!(
        claimed = runtime.report.stats.claimed,
        abandoned = runtime.report.abandoned,
        "task consumer stopped"
    );
    Ok(runtime.report)
}

#[cfg(test)]
mod tests;
