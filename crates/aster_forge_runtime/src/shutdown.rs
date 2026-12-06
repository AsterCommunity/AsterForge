//! Termination signal helpers.
//!
//! This module only waits for process termination signals. Product crates remain
//! responsible for recording audit events, stopping background tasks, flushing
//! buffers, and closing database or network handles in their preferred order.

use std::error::Error;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use aster_forge_logging::Instrument as _;
use aster_forge_utils::numbers::duration_to_u64_millis_saturating;
use futures::FutureExt;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::{PhaseError, PhasePanicked};

type ShutdownFuture = Pin<Box<dyn Future<Output = Result<(), PhaseError>> + Send>>;
type ShutdownPhaseFn = dyn FnMut() -> ShutdownFuture + Send;

/// Termination signal observed by the runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminationSignal {
    /// Unix SIGINT or cross-platform Ctrl+C.
    Interrupt,
    /// Unix SIGTERM.
    Terminate,
}

impl TerminationSignal {
    /// Returns a stable label for logging and tests.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Interrupt => "SIGINT",
            Self::Terminate => "SIGTERM",
        }
    }
}

/// Errors returned while installing signal listeners.
#[derive(Debug, thiserror::Error)]
pub enum RuntimeSignalError {
    /// Failed to install or await a process signal handler.
    #[error("failed to install termination signal handler")]
    Install(#[source] std::io::Error),
}

/// Final status for one shutdown phase.
///
/// A failed phase keeps the error it returned (or [`PhasePanicked`]), shared so the report stays
/// `Clone`. Reach the original type with `downcast_ref` on [`Self::error`].
#[derive(Debug, Clone)]
pub enum ShutdownPhaseStatus {
    /// The phase completed successfully.
    Succeeded,
    /// The phase returned an error or panicked.
    Failed(Arc<dyn Error + Send + Sync>),
    /// The phase exceeded its timeout.
    TimedOut,
}

impl ShutdownPhaseStatus {
    /// Returns whether this phase completed successfully.
    #[must_use]
    pub const fn is_success(&self) -> bool {
        matches!(self, Self::Succeeded)
    }

    /// Returns whether this phase did not complete successfully.
    #[must_use]
    pub const fn is_failure(&self) -> bool {
        !self.is_success()
    }

    /// Returns the phase error, or `None` when the phase succeeded or timed out.
    #[must_use]
    pub fn error(&self) -> Option<&(dyn Error + Send + Sync + 'static)> {
        match self {
            Self::Failed(error) => Some(error.as_ref()),
            Self::Succeeded | Self::TimedOut => None,
        }
    }
}

/// Report for one executed shutdown phase.
#[derive(Debug, Clone)]
pub struct ShutdownPhaseReport {
    /// Stable phase name.
    pub name: &'static str,
    /// Phase result.
    pub status: ShutdownPhaseStatus,
    /// Execution duration.
    pub duration: Duration,
}

/// Aggregate report for a shutdown run.
#[derive(Debug, Clone)]
pub struct ShutdownReport {
    /// Phase reports in execution order.
    pub phases: Vec<ShutdownPhaseReport>,
}

impl ShutdownReport {
    /// Returns a report from phase entries.
    #[must_use]
    pub fn new(phases: Vec<ShutdownPhaseReport>) -> Self {
        Self { phases }
    }

    /// Returns whether any phase failed or timed out.
    #[must_use]
    pub fn has_failures(&self) -> bool {
        self.first_failure().is_some()
    }

    /// Returns the first phase that failed or timed out, in execution order.
    pub(crate) fn first_failure(&self) -> Option<&ShutdownPhaseReport> {
        self.phases.iter().find(|phase| phase.status.is_failure())
    }
}

/// Runs one shutdown phase inside its `shutdown_phase` span and logs its result there; both
/// shutdown executors use it.
pub(crate) async fn run_logged_shutdown_phase<F, Fut>(
    name: &'static str,
    timeout: Option<Duration>,
    phase: F,
) -> ShutdownPhaseReport
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<(), PhaseError>>,
{
    let span = aster_forge_logging::span!(
        INFO,
        "shutdown_phase",
        phase = name,
        timeout_ms = timeout.map(duration_to_u64_millis_saturating)
    );
    async {
        aster_forge_logging::debug!("starting shutdown phase");
        let started_at = Instant::now();
        let status = run_shutdown_phase(timeout, phase).await;
        let duration = started_at.elapsed();
        log_shutdown_phase_status(duration, &status);
        ShutdownPhaseReport {
            name,
            status,
            duration,
        }
    }
    .instrument(span)
    .await
}

/// Logs the result of one shutdown phase inside its `shutdown_phase` span, which carries the
/// phase name and timeout.
fn log_shutdown_phase_status(duration: Duration, status: &ShutdownPhaseStatus) {
    let elapsed_ms = duration_to_u64_millis_saturating(duration);
    match status {
        ShutdownPhaseStatus::Succeeded => {
            aster_forge_logging::info!(elapsed_ms, "shutdown phase completed");
        }
        ShutdownPhaseStatus::Failed(error) => {
            aster_forge_logging::error!(
                elapsed_ms,
                error = error.as_ref() as &dyn Error,
                "shutdown phase failed"
            );
        }
        ShutdownPhaseStatus::TimedOut => {
            aster_forge_logging::error!(elapsed_ms, "shutdown phase timed out");
        }
    }
}

/// Logs the aggregate result of a shutdown run.
pub fn log_shutdown_report(report: &ShutdownReport) {
    if report.has_failures() {
        aster_forge_logging::warn!("shutdown completed with one or more failed phases");
    } else {
        aster_forge_logging::info!("shutdown complete");
    }
}

struct RegisteredShutdownPhase {
    name: &'static str,
    timeout: Option<Duration>,
    phase: Box<ShutdownPhaseFn>,
}

/// Applies the same timeout and unwind boundary to both shutdown executors.
async fn run_shutdown_phase<F, Fut>(timeout: Option<Duration>, phase: F) -> ShutdownPhaseStatus
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<(), PhaseError>>,
{
    // The timeout must be INSIDE the unwind boundary: expiry drops the pending phase future,
    // and a panicking cancellation destructor must not bypass later drain/close phases. Await
    // an owning async block so completed futures are also dropped while still in the boundary.
    AssertUnwindSafe(async {
        let future = async { phase().await };
        match timeout {
            Some(duration) => match tokio::time::timeout(duration, future).await {
                Ok(Ok(())) => ShutdownPhaseStatus::Succeeded,
                Ok(Err(error)) => ShutdownPhaseStatus::Failed(Arc::from(error)),
                Err(_) => ShutdownPhaseStatus::TimedOut,
            },
            None => match future.await {
                Ok(()) => ShutdownPhaseStatus::Succeeded,
                Err(error) => ShutdownPhaseStatus::Failed(Arc::from(error)),
            },
        }
    })
    .catch_unwind()
    .await
    .unwrap_or_else(|_| ShutdownPhaseStatus::Failed(Arc::new(PhasePanicked)))
}

/// Ordered shutdown phase coordinator.
///
/// The coordinator owns phase ordering, timeout handling, duration collection,
/// and error aggregation. Product crates provide the actual phase closures.
/// Phases are `FnMut` so shutdown code can move owned handles into the
/// coordinator and consume them exactly once during the shutdown run.
#[derive(Default)]
pub struct ShutdownCoordinator {
    phases: Vec<RegisteredShutdownPhase>,
}

impl ShutdownCoordinator {
    /// Creates an empty shutdown coordinator.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a shutdown phase.
    pub fn phase<F, Fut>(
        &mut self,
        name: &'static str,
        timeout: Option<Duration>,
        mut phase: F,
    ) -> &mut Self
    where
        F: FnMut() -> Fut + Send + 'static,
        Fut: Future<Output = Result<(), PhaseError>> + Send + 'static,
    {
        self.phases.push(RegisteredShutdownPhase {
            name,
            timeout,
            phase: Box::new(move || Box::pin(phase())),
        });
        self
    }

    /// Runs phases sequentially and returns a report.
    ///
    /// Later phases still run when an earlier phase fails. This lets product
    /// shutdown code make best-effort progress through independent resources.
    /// Construction, polling, and completion/timeout destruction panics become failed phase
    /// reports. Panic payloads are not copied into the public report.
    pub async fn run(&mut self) -> ShutdownReport {
        let mut reports = Vec::with_capacity(self.phases.len());

        for phase in &mut self.phases {
            reports
                .push(run_logged_shutdown_phase(phase.name, phase.timeout, &mut phase.phase).await);
        }

        ShutdownReport::new(reports)
    }

    /// Returns how many phases are registered.
    #[must_use]
    pub fn len(&self) -> usize {
        self.phases.len()
    }

    /// Returns whether no phases are registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.phases.is_empty()
    }
}

/// Waits until the process receives a termination signal.
///
/// # Errors
///
/// Returns an error when the platform signal listeners cannot be installed or all listener streams
/// terminate before delivering a signal.
pub async fn wait_for_termination_signal() -> Result<TerminationSignal, RuntimeSignalError> {
    let signal = wait_for_signal_impl().await?;
    aster_forge_logging::info!(
        signal = signal.as_str(),
        "received termination signal, shutting down gracefully..."
    );
    Ok(signal)
}

/// Spawns a task that waits for a termination signal, cancels `shutdown_token`,
/// and then runs `on_signal`.
///
/// This keeps product entrypoints from duplicating the same signal-listener
/// task while leaving the actual server stop primitive product-specific.
pub fn spawn_termination_signal_handler<F, Fut>(
    shutdown_token: CancellationToken,
    on_signal: F,
) -> JoinHandle<()>
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    tokio::spawn(async move {
        if let Err(error) = wait_for_termination_signal().await {
            aster_forge_logging::error!(
                error = &error as &dyn Error,
                "shutdown signal listener failed"
            );
        }
        shutdown_token.cancel();
        on_signal().await;
    })
}

#[cfg(unix)]
async fn wait_for_signal_impl() -> Result<TerminationSignal, RuntimeSignalError> {
    use tokio::signal::unix::{SignalKind, signal};

    let mut sigint = signal(SignalKind::interrupt()).map_err(RuntimeSignalError::Install)?;
    let mut sigterm = signal(SignalKind::terminate()).map_err(RuntimeSignalError::Install)?;

    tokio::select! {
        _ = sigint.recv() => Ok(TerminationSignal::Interrupt),
        _ = sigterm.recv() => Ok(TerminationSignal::Terminate),
    }
}

#[cfg(not(unix))]
async fn wait_for_signal_impl() -> Result<TerminationSignal, RuntimeSignalError> {
    tokio::signal::ctrl_c()
        .await
        .map_err(RuntimeSignalError::Install)?;
    Ok(TerminationSignal::Interrupt)
}

#[cfg(test)]
mod tests {
    use super::{
        ShutdownCoordinator, ShutdownPhaseStatus, ShutdownReport, TerminationSignal,
        log_shutdown_report,
    };
    use std::time::Duration;

    #[test]
    fn termination_signal_reports_stable_labels() {
        assert_eq!(TerminationSignal::Interrupt.as_str(), "SIGINT");
        assert_eq!(TerminationSignal::Terminate.as_str(), "SIGTERM");
    }

    #[tokio::test]
    async fn shutdown_coordinator_runs_all_phases_in_order() {
        let mut coordinator = ShutdownCoordinator::new();
        coordinator
            .phase("tasks", None, || async { Ok(()) })
            .phase("audit", None, || async { Err("flush failed".into()) })
            .phase("db", None, || async { Ok(()) });

        let report = coordinator.run().await;

        assert_eq!(coordinator.len(), 3);
        assert!(report.has_failures());
        assert_eq!(report.phases[0].name, "tasks");
        assert!(report.phases[0].status.is_success());
        assert!(matches!(
            &report.phases[1].status,
            ShutdownPhaseStatus::Failed(error) if error.to_string() == "flush failed"
        ));
        assert!(report.phases[2].status.is_success());
    }

    #[test]
    fn shutdown_report_logger_accepts_success_and_failure_reports() {
        super::log_shutdown_report(&super::ShutdownReport::new(vec![
            super::ShutdownPhaseReport {
                name: "tasks",
                status: ShutdownPhaseStatus::Succeeded,
                duration: Duration::from_millis(1),
            },
        ]));

        super::log_shutdown_report(&super::ShutdownReport::new(vec![
            super::ShutdownPhaseReport {
                name: "database",
                status: ShutdownPhaseStatus::Failed(std::sync::Arc::new(std::io::Error::other(
                    "close failed",
                ))),
                duration: Duration::from_millis(1),
            },
        ]));
    }

    #[tokio::test]
    async fn shutdown_coordinator_reports_timeouts() {
        let mut coordinator = ShutdownCoordinator::new();
        coordinator.phase("slow", Some(Duration::from_millis(1)), || async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            Ok(())
        });

        let report = coordinator.run().await;

        assert!(report.has_failures());
        assert!(matches!(
            report.phases[0].status,
            ShutdownPhaseStatus::TimedOut
        ));
        assert!(report.phases[0].status.error().is_none());
    }

    #[tokio::test]
    async fn shutdown_coordinator_supports_consumed_phase_handles() {
        let mut coordinator = ShutdownCoordinator::new();
        let mut owned_handle = Some("resource");
        coordinator.phase("owned", None, move || {
            let handle = owned_handle.take();
            async move {
                if handle == Some("resource") {
                    Ok(())
                } else {
                    Err("resource already consumed".into())
                }
            }
        });

        let report = coordinator.run().await;

        assert!(!report.has_failures());
        assert!(report.phases[0].status.is_success());
    }

    #[test]
    fn empty_shutdown_report_is_successful_and_empty_coordinator_is_observable() {
        let coordinator = ShutdownCoordinator::new();
        assert!(coordinator.is_empty());
        assert_eq!(coordinator.len(), 0);
        let report = ShutdownReport::new(Vec::new());
        assert!(!report.has_failures());
        log_shutdown_report(&report);
    }
}
