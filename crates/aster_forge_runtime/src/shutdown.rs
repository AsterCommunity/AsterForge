//! Termination signal helpers.

use std::error::Error;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::{Duration, Instant};

use aster_forge_logging::Instrument as _;
use aster_forge_utils::numbers::duration_to_u64_millis_saturating;
use futures::FutureExt;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::{PhaseError, PhasePanicked};

/// Termination signal observed by the runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TerminationSignal {
    /// Unix SIGINT or cross-platform Ctrl+C.
    Interrupt,
    /// Unix SIGTERM. Windows has no SIGTERM: only Ctrl+C reaches the runtime there.
    #[cfg(unix)]
    Terminate,
}

impl TerminationSignal {
    /// Returns a stable label for logging and tests.
    #[must_use]
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Interrupt => "SIGINT",
            #[cfg(unix)]
            Self::Terminate => "SIGTERM",
        }
    }
}

/// Errors returned while installing signal listeners.
#[derive(Debug, thiserror::Error)]
pub(crate) enum RuntimeSignalError {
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

/// Runs one shutdown phase inside its `shutdown_phase` span and logs its result there.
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
pub(crate) fn log_shutdown_report(report: &ShutdownReport) {
    if report.has_failures() {
        aster_forge_logging::warn!("shutdown completed with one or more failed phases");
    } else {
        aster_forge_logging::info!("shutdown complete");
    }
}

/// Applies the timeout and unwind boundary to one shutdown phase.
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

/// The runtime's installed termination signal listeners: registered handlers on Unix, the
/// Ctrl+C registration on other platforms.
pub(crate) struct SignalListeners {
    #[cfg(unix)]
    sigint: tokio::signal::unix::Signal,
    #[cfg(unix)]
    sigterm: tokio::signal::unix::Signal,
    #[cfg(not(unix))]
    _private: (),
}

/// The function that installs the platform's termination signal listeners. Production runs the
/// real installer; the parameter exists so the runtime's failure behavior can be tested with
/// one that always fails.
pub(crate) type InstallTerminationSignals = fn() -> Result<SignalListeners, RuntimeSignalError>;

/// Installs the platform's termination signal listeners. The runtime calls it before startup,
/// so an environment that refuses signal handlers (a seccomp profile, a hardened container)
/// fails the runtime with [`crate::AsterRuntimeError::SignalInstall`] instead of exiting
/// gracefully with status 0.
///
/// # Errors
///
/// Returns [`RuntimeSignalError::Install`] when the platform refuses to register the handlers.
#[cfg_attr(
    windows,
    expect(
        clippy::unnecessary_wraps,
        reason = "the windows install is \
infallible; the Result keeps the unix registration failure and the injectable test \
contract"
    )
)]
pub(crate) fn install_termination_signal_listeners() -> Result<SignalListeners, RuntimeSignalError>
{
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};

        let sigint = signal(SignalKind::interrupt()).map_err(RuntimeSignalError::Install)?;
        let sigterm = signal(SignalKind::terminate()).map_err(RuntimeSignalError::Install)?;
        Ok(SignalListeners { sigint, sigterm })
    }
    #[cfg(not(unix))]
    {
        // Windows registers its Ctrl+C handler when the wait is first polled, so there is
        // nothing to install here; the wait reports its own failure.
        Ok(SignalListeners { _private: () })
    }
}

impl SignalListeners {
    /// Waits until the process receives a termination signal.
    ///
    /// It only waits for process termination signals. Product crates remain
    /// responsible for recording audit events, stopping background tasks, flushing
    /// buffers, and closing database or network handles in their preferred order.
    ///
    /// # Errors
    ///
    /// Returns an error when the platform signal wait cannot be established or the listener
    /// streams terminate before delivering a signal.
    pub(crate) async fn wait(mut self) -> Result<TerminationSignal, RuntimeSignalError> {
        let signal = self.wait_impl().await?;
        aster_forge_logging::info!(
            signal = signal.as_str(),
            "received termination signal, shutting down gracefully..."
        );
        Ok(signal)
    }

    #[cfg(unix)]
    async fn wait_impl(&mut self) -> Result<TerminationSignal, RuntimeSignalError> {
        tokio::select! {
            _ = self.sigint.recv() => Ok(TerminationSignal::Interrupt),
            _ = self.sigterm.recv() => Ok(TerminationSignal::Terminate),
        }
    }

    #[cfg(not(unix))]
    async fn wait_impl(&mut self) -> Result<TerminationSignal, RuntimeSignalError> {
        tokio::signal::ctrl_c()
            .await
            .map_err(RuntimeSignalError::Install)?;
        Ok(TerminationSignal::Interrupt)
    }
}

/// Spawns a task that waits for a termination signal on `listeners`, cancels
/// `shutdown_token`, and then runs `on_signal` when the takeover gate says a service
/// exists for it to stop.
///
/// This keeps product entrypoints from duplicating the same signal-listener
/// task while leaving the actual server stop primitive product-specific.
pub(crate) fn spawn_termination_signal_handler<F, Fut>(
    listeners: SignalListeners,
    shutdown_token: CancellationToken,
    gate: std::sync::Arc<crate::takeover::TakeoverGate>,
    on_signal: F,
) -> JoinHandle<()>
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    tokio::spawn(async move {
        if let Err(error) = listeners.wait().await {
            aster_forge_logging::error!(
                error = &error as &dyn Error,
                "shutdown signal listener failed"
            );
        }
        if !gate.note_signal() {
            // The runtime already decided the service ended without a signal and aborts
            // this idle handler; it must not start a stop hook nobody will await.
            return;
        }
        shutdown_token.cancel();
        // The product stop hook only runs for a service that exists: a signal during
        // startup cancels startup, and there is nothing for the hook to stop. A signal
        // racing the takeover waits for the runtime's decision, so neither running the
        // hook for a service that never exists nor skipping it for one that does is
        // lost (#912).
        if gate.decide().await {
            on_signal().await;
        }
    })
}

#[cfg(test)]
#[expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]
mod tests {
    use super::{
        ShutdownPhaseReport, ShutdownPhaseStatus, ShutdownReport, TerminationSignal,
        log_shutdown_report,
    };
    use crate::{RuntimeComponentBuilder, RuntimeComponentRegistry};
    use std::time::Duration;

    /// A registry whose one component registers `phases`, which run in registration order.
    fn phases(register: impl FnOnce(&mut RuntimeComponentBuilder<'_>)) -> RuntimeComponentRegistry {
        let mut registry = RuntimeComponentRegistry::new();
        register(&mut registry.component("owner"));
        registry
    }

    #[test]
    fn termination_signal_reports_stable_labels() {
        assert_eq!(TerminationSignal::Interrupt.as_str(), "SIGINT");
        #[cfg(unix)]
        assert_eq!(TerminationSignal::Terminate.as_str(), "SIGTERM");
    }

    #[tokio::test]
    async fn shutdown_runs_every_phase_in_order_past_a_failure() {
        let mut registry = phases(|component| {
            component
                .shutdown("tasks", None, || async { Ok(()) })
                .shutdown("audit", None, || async { Err("flush failed".into()) })
                .shutdown("db", None, || async { Ok(()) });
        });

        let report = registry.shutdown().await;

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
        log_shutdown_report(&ShutdownReport::new(vec![ShutdownPhaseReport {
            name: "tasks",
            status: ShutdownPhaseStatus::Succeeded,
            duration: Duration::from_millis(1),
        }]));

        log_shutdown_report(&ShutdownReport::new(vec![ShutdownPhaseReport {
            name: "database",
            status: ShutdownPhaseStatus::Failed(std::sync::Arc::new(std::io::Error::other(
                "close failed",
            ))),
            duration: Duration::from_millis(1),
        }]));
    }

    #[tokio::test]
    async fn shutdown_reports_timeouts() {
        let mut registry = phases(|component| {
            component.shutdown("slow", Some(Duration::from_millis(1)), || async {
                tokio::time::sleep(Duration::from_millis(50)).await;
                Ok(())
            });
        });

        let report = registry.shutdown().await;

        assert!(report.has_failures());
        assert!(matches!(
            report.phases[0].status,
            ShutdownPhaseStatus::TimedOut
        ));
        assert!(report.phases[0].status.error().is_none());
    }

    #[test]
    fn empty_shutdown_report_is_successful() {
        let report = ShutdownReport::new(Vec::new());
        assert!(!report.has_failures());
        log_shutdown_report(&report);
    }
}
