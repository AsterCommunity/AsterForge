//! The runner of one [`TaskConsumer`]: claims into free slots, executes, and stops in two stages.
//! Only [`BackgroundTaskComponent`](crate::BackgroundTaskComponent) runs it.

use std::sync::atomic::Ordering;
use std::time::Duration;

use aster_forge_logging::Instrument;
use aster_forge_utils::numbers::duration_to_u64_millis_saturating;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::{TaskConsumer, TaskConsumerConfig, TaskRuntimeStatus};
mod backoff;

use crate::{DispatchStats, TaskDispatchOutcome};
use backoff::{
    BackgroundTaskDispatchBackoff, BackgroundTaskDispatchIteration, BackgroundTaskDispatchTrigger,
};

impl TaskRuntimeStatus {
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
}

/// Final statistics. Unknown claim outcomes and abandoned handlers retain their durable leases.
#[derive(Debug, Default)]
pub(crate) struct TaskConsumerReport {
    /// Outcome counters for dispatch, execution, and release.
    pub(crate) stats: DispatchStats,
    /// Handler executions that returned an error.
    pub(crate) execution_errors: usize,
    /// Claim attempts that failed against storage.
    pub(crate) claim_errors: usize,
    /// Unstarted-claim releases that failed against storage.
    pub(crate) release_errors: usize,
    /// Handlers still executing when shutdown ended; their durable leases are retained.
    pub(crate) abandoned: usize,
    /// Claim operations still in flight when shutdown ended.
    pub(crate) abandoned_claims: usize,
    /// Unstarted-claim release operations still in flight when shutdown ended.
    pub(crate) abandoned_releases: usize,
}

/// The longest poll delay a deadline is built from: tokio's own bound for a far-off sleep. A
/// product's poll interval comes from its configuration, and one past it would overflow the
/// clock: the timer then fires only in about 30 years.
const MAX_POLL_DELAY: Duration = Duration::from_hours(24 * 365 * 30);

/// When the next timer poll is due: `delay` from `now`, capped at [`MAX_POLL_DELAY`].
#[expect(
    clippy::arithmetic_side_effects,
    reason = "an instant read now plus at most 30 years cannot overflow"
)]
fn poll_deadline(now: Instant, delay: Duration) -> Instant {
    now + delay.min(MAX_POLL_DELAY)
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
    /// Edge-triggers execution-failure logs across the runner's tasks.
    execution_failures: aster_forge_logging::FailureEdge,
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
            execution_failures: aster_forge_logging::FailureEdge::new(),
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
        self.next_poll = poll_deadline(Instant::now(), delay);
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
            Ok(Ok(outcome)) => {
                self.report.stats.add_outcome(outcome);
                if self.execution_failures.recovered() == aster_forge_logging::Recovery::RunEnded {
                    aster_forge_logging::info!("task consumer executions recovered");
                }
            }
            Ok(Err(error)) => {
                self.report.execution_errors = self.report.execution_errors.saturating_add(1);
                // The product's text may hold personal data: DEBUG only, escaped; the edge
                // below carries only its classification (#294 P3: the first failure of a run
                // at WARN, repeats at DEBUG).
                aster_forge_logging::debug!(
                    error = ?aster_forge_logging::EscapedChain::new(&error),
                    "task consumer execution failed"
                );
                let error_kind = self.consumer.error_kind(&error);
                if self.execution_failures.failed() == aster_forge_logging::FailureRun::Started {
                    aster_forge_logging::warn!(error_kind, "task consumer execution failed");
                } else {
                    aster_forge_logging::debug!(error_kind, "task consumer execution failed");
                }
            }
            Err(error) => {
                self.report.execution_errors = self.report.execution_errors.saturating_add(1);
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
                // The product's text may hold personal data: DEBUG only, escaped; WARN below
                // carries only its classification.
                aster_forge_logging::debug!(
                    error = ?aster_forge_logging::EscapedChain::new(&error),
                    "task consumer claim failed"
                );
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
                self.report.stats.claimed = self.report.stats.claimed.saturating_add(1);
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
        self.report.claim_errors = self.report.claim_errors.saturating_add(1);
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
                self.report.release_errors = self.report.release_errors.saturating_add(1);
                // The product's text may hold personal data: DEBUG only, escaped; WARN below
                // carries only its classification.
                aster_forge_logging::debug!(
                    error = ?aster_forge_logging::EscapedChain::new(&error),
                    "unstarted task release failed"
                );
                aster_forge_logging::warn!(
                    error_kind = self.consumer.error_kind(&error),
                    "unstarted task release failed; awaiting lease expiry"
                );
            }
            Err(error) => {
                self.report.release_errors = self.report.release_errors.saturating_add(1);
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
                self.status.observe_claim_answered();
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
pub(crate) async fn run_task_consumer<C: TaskConsumer>(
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
                #[expect(clippy::arithmetic_side_effects, reason = "the shutdown budget is at most 24 hours (`TaskConsumerConfig::validate`, which `run_task_consumer` runs first), so a deadline that far from now cannot overflow")]
                let deadline = Instant::now() + runtime.config.drain_timeout;
                runtime.phase = ConsumerPhase::Draining(deadline);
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
                    #[expect(clippy::arithmetic_side_effects, reason = "the shutdown budget is at most 24 hours (`TaskConsumerConfig::validate`, which `run_task_consumer` runs first), so a deadline that far from now cannot overflow")]
                    let deadline = Instant::now() + runtime.config.cancellation_timeout;
                    runtime.phase = ConsumerPhase::Cancelling(deadline);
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
    let report = &runtime.report;
    aster_forge_logging::info!(
        claimed = report.stats.claimed,
        succeeded = report.stats.succeeded,
        retried = report.stats.retried,
        failed = report.stats.failed,
        canceled = report.stats.canceled,
        execution_errors = report.execution_errors,
        claim_errors = report.claim_errors,
        release_errors = report.release_errors,
        abandoned = report.abandoned,
        abandoned_claims = report.abandoned_claims,
        abandoned_releases = report.abandoned_releases,
        "task consumer stopped"
    );
    Ok(runtime.report)
}

#[cfg(test)]
mod tests;
