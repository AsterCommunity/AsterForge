//! Startup phase coordination primitives.

use std::error::Error;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use aster_forge_logging::Instrument as _;
use aster_forge_utils::numbers::duration_to_u64_millis_saturating;
use futures::FutureExt;

use tokio_util::sync::CancellationToken;

use crate::{PhaseError, PhasePanicked};

type StartupFuture = Pin<Box<dyn Future<Output = Result<(), PhaseError>> + Send>>;
type StartupPhaseFn = dyn FnMut() -> StartupFuture + Send;

/// Error returned by runtime temporary directory helpers.
#[derive(Debug, thiserror::Error)]
pub enum RuntimeTempDirError {
    /// The scope is not one safe path segment.
    #[error("invalid runtime temp scope: {problem}")]
    InvalidScope {
        /// Why it was refused.
        problem: RuntimeTempScopeProblem,
    },
    /// The filesystem operation failed.
    #[error("runtime temp directory io failed")]
    Io(#[from] std::io::Error),
}

/// Why [`create_runtime_temp_dir_guard`] refused a scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RuntimeTempScopeProblem {
    /// The scope is empty.
    #[error("must not be empty")]
    Empty,
    /// The scope contains something other than ASCII letters, digits, `-` and `_`.
    #[error("may contain only ASCII letters, digits, '-' and '_'")]
    InvalidCharacter,
}

/// Ensures the short-lived runtime temporary directory exists.
///
/// The directory is derived from [`aster_forge_utils::paths::runtime_temp_dir`], so all Aster
/// services use the same `_runtime` namespace under their configured temporary root. Products keep
/// ownership of when the directory is cleaned and how IO errors are mapped into their own error
/// types.
///
/// # Errors
///
/// Returns an I/O error when the runtime temporary directory cannot be created.
pub async fn ensure_runtime_temp_dir(temp_root: &str) -> std::io::Result<String> {
    let runtime_temp_dir = aster_forge_utils::paths::runtime_temp_dir(temp_root);
    tokio::fs::create_dir_all(&runtime_temp_dir).await?;
    Ok(runtime_temp_dir)
}

/// Creates a scope-local runtime temporary directory guarded by RAII cleanup.
///
/// The returned [`aster_forge_utils::raii::TempDirGuard`] removes the created directory on drop.
/// This helper is intended for one operation, such as image rendering, archive extraction, or
/// temporary external command output. It should not guard the shared `_runtime` root itself.
///
/// # Errors
///
/// Returns an error when `scope` is not one safe path segment or either temporary directory cannot
/// be created.
pub async fn create_runtime_temp_dir_guard(
    temp_root: &str,
    scope: &str,
    cleanup_label: &'static str,
) -> Result<aster_forge_utils::raii::TempDirGuard, RuntimeTempDirError> {
    validate_runtime_temp_scope(scope)?;
    let runtime_temp_dir = ensure_runtime_temp_dir(temp_root).await?;
    let scoped_root = aster_forge_utils::paths::join_path(&runtime_temp_dir, scope);
    let temp_dir = aster_forge_utils::paths::join_path(
        &scoped_root,
        &aster_forge_utils::id::new_short_token(),
    );
    tokio::fs::create_dir_all(&temp_dir).await?;
    Ok(aster_forge_utils::raii::TempDirGuard::new(
        PathBuf::from(temp_dir),
        cleanup_label,
    ))
}

fn validate_runtime_temp_scope(scope: &str) -> Result<(), RuntimeTempDirError> {
    let problem = if scope.is_empty() {
        RuntimeTempScopeProblem::Empty
    } else if scope
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
    {
        return Ok(());
    } else {
        RuntimeTempScopeProblem::InvalidCharacter
    };
    Err(RuntimeTempDirError::InvalidScope { problem })
}

/// Failure policy for one startup phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartupPhaseFailurePolicy {
    /// A failure aborts startup and stops later phases.
    Required,
    /// A failure is recorded and startup continues.
    Optional,
}

impl StartupPhaseFailurePolicy {
    /// Returns the stable lowercase name logged as the `policy` of a `startup_phase` span.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Required => "required",
            Self::Optional => "optional",
        }
    }
}

/// The span every startup phase runs in: it frames the phase's own events and Forge's.
fn startup_phase_span(
    name: &'static str,
    policy: StartupPhaseFailurePolicy,
) -> aster_forge_logging::Span {
    aster_forge_logging::span!(
        INFO,
        "startup_phase",
        phase = name,
        policy = policy.as_str()
    )
}

/// Final status for one startup phase.
///
/// A failed phase keeps the error it returned (or [`PhasePanicked`]), shared so the report stays
/// `Clone`. Reach the original type with `downcast_ref` on [`Self::error`].
#[derive(Debug, Clone)]
pub enum StartupPhaseStatus {
    /// The phase completed successfully.
    Succeeded,
    /// A required phase failed and startup stopped.
    Failed(Arc<dyn Error + Send + Sync>),
    /// An optional phase failed and startup continued.
    SkippedAfterFailure(Arc<dyn Error + Send + Sync>),
}

impl StartupPhaseStatus {
    /// Returns the phase error, or `None` when the phase succeeded.
    #[must_use]
    pub fn error(&self) -> Option<&(dyn Error + Send + Sync + 'static)> {
        match self {
            Self::Succeeded => None,
            Self::Failed(error) | Self::SkippedAfterFailure(error) => Some(error.as_ref()),
        }
    }

    /// Returns whether this phase completed successfully.
    #[must_use]
    pub const fn is_success(&self) -> bool {
        matches!(self, Self::Succeeded)
    }

    /// Returns whether this phase reported an error.
    #[must_use]
    pub const fn is_failure(&self) -> bool {
        !self.is_success()
    }
}

/// Maps one phase result to its report status under the phase's failure policy.
fn phase_status(
    policy: StartupPhaseFailurePolicy,
    result: Result<(), PhaseError>,
) -> StartupPhaseStatus {
    match result {
        Ok(()) => StartupPhaseStatus::Succeeded,
        Err(error) if policy == StartupPhaseFailurePolicy::Optional => {
            StartupPhaseStatus::SkippedAfterFailure(Arc::from(error))
        }
        Err(error) => StartupPhaseStatus::Failed(Arc::from(error)),
    }
}

/// Report for one executed startup phase.
#[derive(Debug, Clone)]
pub struct StartupPhaseReport {
    /// Stable phase name.
    pub name: &'static str,
    /// Failure policy used by the phase.
    pub failure_policy: StartupPhaseFailurePolicy,
    /// Phase result.
    pub status: StartupPhaseStatus,
    /// Execution duration.
    pub duration: Duration,
}

/// Aggregate report for a startup run.
#[derive(Debug, Clone)]
pub struct StartupReport {
    /// Phase reports in execution order.
    pub phases: Vec<StartupPhaseReport>,
    /// Whether a termination signal cancelled startup before all phases ran.
    cancelled: bool,
}

/// Logs a phase's status inside its `startup_phase` span, which carries the phase name.
fn log_startup_phase_status(duration: Duration, status: &StartupPhaseStatus) {
    let elapsed_ms = duration_to_u64_millis_saturating(duration);
    match status {
        StartupPhaseStatus::Succeeded => {
            aster_forge_logging::info!(elapsed_ms, "startup phase completed");
        }
        StartupPhaseStatus::SkippedAfterFailure(error) => {
            aster_forge_logging::warn!(
                elapsed_ms,
                error = error.as_ref() as &dyn Error,
                "optional startup phase failed; continuing startup"
            );
        }
        StartupPhaseStatus::Failed(error) => {
            aster_forge_logging::error!(
                elapsed_ms,
                error = error.as_ref() as &dyn Error,
                "startup phase failed"
            );
        }
    }
}

impl StartupReport {
    /// Returns a report from phase entries.
    #[must_use]
    pub fn new(phases: Vec<StartupPhaseReport>) -> Self {
        Self {
            phases,
            cancelled: false,
        }
    }

    /// Marks the report: a termination signal cancelled startup before all phases ran.
    pub(crate) fn mark_cancelled(&mut self) {
        self.cancelled = true;
    }

    /// Returns whether a termination signal cancelled startup before all phases ran.
    #[must_use]
    pub fn was_cancelled(&self) -> bool {
        self.cancelled
    }

    /// Returns whether startup was aborted by a required phase failure.
    #[must_use]
    pub fn aborted(&self) -> bool {
        self.abort_cause().is_some()
    }

    /// Returns the required phase that aborted startup and its error.
    pub(crate) fn abort_cause(&self) -> Option<(&'static str, &Arc<dyn Error + Send + Sync>)> {
        self.phases.iter().find_map(|phase| match &phase.status {
            StartupPhaseStatus::Failed(error)
                if phase.failure_policy == StartupPhaseFailurePolicy::Required =>
            {
                Some((phase.name, error))
            }
            StartupPhaseStatus::Succeeded
            | StartupPhaseStatus::Failed(_)
            | StartupPhaseStatus::SkippedAfterFailure(_) => None,
        })
    }

    /// Returns whether any phase reported an error.
    #[must_use]
    pub fn has_failures(&self) -> bool {
        self.phases.iter().any(|phase| phase.status.is_failure())
    }
}

struct RegisteredStartupPhase {
    component: &'static str,
    name: &'static str,
    failure_policy: StartupPhaseFailurePolicy,
    phase: Box<StartupPhaseFn>,
}

/// Aborts a phase task when the startup loop drops its handle before joining it.
struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Ordered startup phase coordinator.
///
/// The coordinator owns phase ordering, failure policy handling, duration collection, and tracing.
/// Product crates provide closures for the actual startup work and decide how to map report data
/// into their own diagnostics or admin surfaces.
///
/// The coordinator provides the product-neutral mechanics for ordered startup phase execution:
/// duration collection, optional phase failure handling, report aggregation, and shared tracing.
/// Product crates still own concrete initialization work such as migrations, cache creation,
/// driver loading, runtime config reload, audit setup, and application state construction.
#[derive(Default)]
pub(crate) struct StartupCoordinator {
    phases: Vec<RegisteredStartupPhase>,
    /// Components whose at least one startup phase began executing. A component with no startup
    /// phases never appears here; its shutdown phases always run.
    started_components: Vec<&'static str>,
}

impl StartupCoordinator {
    /// Registers a startup phase with an explicit failure policy, owned by `component`.
    pub(crate) fn phase<F, Fut>(
        &mut self,
        component: &'static str,
        name: &'static str,
        failure_policy: StartupPhaseFailurePolicy,
        mut phase: F,
    ) -> &mut Self
    where
        F: FnMut() -> Fut + Send + 'static,
        Fut: Future<Output = Result<(), PhaseError>> + Send + 'static,
    {
        self.phases.push(RegisteredStartupPhase {
            component,
            name,
            failure_policy,
            phase: Box::new(move || Box::pin(phase())),
        });
        self
    }

    /// Returns whether a startup phase of `component` began executing: its phase constructor was
    /// invoked, including a phase interrupted or failed mid-way. A component whose startup phases
    /// were never reached returns `false`; its shutdown phases are skipped.
    pub(crate) fn component_started(&self, component: &'static str) -> bool {
        self.started_components.contains(&component)
    }

    /// Runs registered phases in order.
    ///
    /// Required phase failures stop later phases. Optional phase failures are logged and included in
    /// the report while later phases continue.
    /// Callback construction and polling panics follow the same required/optional policy. This
    /// lets the runtime clean up components that started before a product startup hook panicked.
    pub(crate) async fn run(&mut self, shutdown: &CancellationToken) -> StartupReport {
        let mut reports = Vec::with_capacity(self.phases.len());
        let mut cancelled = false;
        let mut started = Vec::new();

        for phase in &mut self.phases {
            // Cancellation before a phase starts must not run its constructor: construction
            // can have side effects that an absent phase report would hide. A component whose
            // first startup phase never starts is not closed by the runtime's shutdown.
            if shutdown.is_cancelled() {
                cancelled = true;
                break;
            }
            if !started.contains(&phase.component) {
                started.push(phase.component);
            }
            let span = startup_phase_span(phase.name, phase.failure_policy);
            // A termination signal interrupts a hung phase mid-await: the phase future is
            // dropped, the phase and everything after it stay absent from the report, and the
            // caller sees the cancelled marker. The phase runs in its own task so a destructor
            // panic — including the one from dropping a hung future on cancellation — stays
            // isolated in that task instead of unwinding through `run` and skipping component
            // cleanup. The task races the same token and returns on cancellation itself, so a
            // cancelled startup runs no later phase.
            let prepared = std::panic::catch_unwind(AssertUnwindSafe(|| (phase.phase)()));
            let future: Pin<Box<dyn Future<Output = Result<(), PhaseError>> + Send>> =
                match prepared {
                    Ok(future) => future,
                    Err(_) => Box::pin(std::future::ready(Err(PhasePanicked.into()))),
                };
            let policy = phase.failure_policy;
            // A dropped `run` future (for example a caller abandoning startup) must not leave
            // the phase task detached and running: abort it when the handle drops. Aborting
            // drops the future inside the task, where the task's own catch_unwind isolates a
            // destructor panic the same way cancellation does.
            let joined = tokio::spawn({
                let shutdown = shutdown.clone();
                async move {
                    aster_forge_logging::debug!("starting startup phase");
                    let started_at = Instant::now();
                    // The owning async block drops the future inside the catch_unwind
                    // boundary, so a destructor panic after completion is a phase panic
                    // rather than a task panic.
                    #[expect(
                        clippy::redundant_async_block,
                        reason = "the owning async block drops the phase future inside catch_unwind"
                    )]
                    let outcome = tokio::select! {
                        biased;
                        () = shutdown.cancelled() => None,
                        result = AssertUnwindSafe(async move { future.await })
                            .catch_unwind() => Some(match result {
                                Ok(result) => result,
                                Err(_) => Err(PhasePanicked.into()),
                            }),
                    };
                    let result = outcome?;
                    let duration = started_at.elapsed();
                    let status = phase_status(policy, result);
                    log_startup_phase_status(duration, &status);
                    Some((status, duration))
                }
                .with_current_dispatch()
                .instrument(span)
            });
            // The task is joined below or aborted on cancellation; a drop of this future
            // before either must not leave it running detached.
            let abort_on_drop = AbortOnDrop(joined.abort_handle());
            let stepped = tokio::select! {
                biased;
                // The abort guard cancels the task when this future is dropped; a cancellation
                // that won inside the task, including a destructor panic of the future it
                // dropped, is still a cancelled startup.
                () = shutdown.cancelled() => None,
                joined = joined => match joined {
                    Ok(step) => step,
                    Err(_) if shutdown.is_cancelled() => None,
                    // The task panicked outside the phase's catch_unwind: a phase panic,
                    // not a cancellation.
                    Err(_) => Some((
                        phase_status(policy, Err(PhasePanicked.into())),
                        Duration::ZERO,
                    )),
                },
            };
            drop(abort_on_drop);
            let Some((status, duration)) = stepped else {
                cancelled = true;
                break;
            };

            let should_abort = matches!(status, StartupPhaseStatus::Failed(_));
            reports.push(StartupPhaseReport {
                name: phase.name,
                failure_policy: phase.failure_policy,
                status,
                duration,
            });
            if should_abort {
                break;
            }
        }

        self.started_components = started;
        let mut report = StartupReport::new(reports);
        if cancelled {
            report.mark_cancelled();
        }
        report
    }
}

#[cfg(test)]
mod tests;
