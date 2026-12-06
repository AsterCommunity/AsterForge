//! Startup phase coordination primitives.
//!
//! This module provides the product-neutral mechanics for ordered startup phase execution:
//! duration collection, optional phase failure handling, report aggregation, and shared tracing.
//! Product crates still own concrete initialization work such as migrations, cache creation,
//! driver loading, runtime config reload, audit setup, and application state construction.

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
}

/// Value returned by a startup phase together with its execution report.
#[derive(Debug, Clone)]
pub struct StartupPhaseOutcome<T> {
    /// Value returned by the product startup phase.
    pub value: T,
    /// Report for the executed phase.
    pub report: StartupPhaseReport,
}

/// Runs one required startup phase that returns a product-owned value.
///
/// This helper is useful for startup steps that construct resources such as database handles,
/// runtime config snapshots, cache backends, driver registries, or application state. The phase
/// returns any error that converts into [`PhaseError`] (a product or Forge error, or a
/// [`PhaseError`] itself), like [`run_optional_startup_phase`]. The phase runs inside a
/// `startup_phase` span. A failure is returned, not logged above DEBUG: the caller decides how to
/// report it.
///
/// # Errors
///
/// Returns the error produced by `phase` as a [`PhaseError`]. Reach the original type with
/// `downcast_ref` (or `downcast`).
pub async fn run_required_startup_phase<F, Fut, T, E>(
    name: &'static str,
    phase: F,
) -> Result<StartupPhaseOutcome<T>, PhaseError>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<T, E>>,
    E: Into<PhaseError>,
{
    let policy = StartupPhaseFailurePolicy::Required;
    async move {
        aster_forge_logging::debug!("starting startup phase");
        let started_at = Instant::now();
        let result = phase().await;
        let duration = started_at.elapsed();
        let elapsed_ms = duration_to_u64_millis_saturating(duration);
        match result {
            Ok(value) => {
                aster_forge_logging::info!(elapsed_ms, "startup phase completed");
                Ok(StartupPhaseOutcome {
                    value,
                    report: StartupPhaseReport {
                        name,
                        failure_policy: policy,
                        status: StartupPhaseStatus::Succeeded,
                        duration,
                    },
                })
            }
            Err(error) => {
                let error = error.into();
                aster_forge_logging::debug!(
                    elapsed_ms,
                    error = error.as_ref() as &dyn Error,
                    "required startup phase failed; returning the error"
                );
                Err(error)
            }
        }
    }
    .instrument(startup_phase_span(name, policy))
    .await
}

/// Runs one optional startup phase and returns its report.
///
/// Optional phase failures are logged and represented as
/// [`StartupPhaseStatus::SkippedAfterFailure`] with the original error, but the error does not
/// abort startup. The phase runs inside a `startup_phase` span.
pub async fn run_optional_startup_phase<F, Fut, E>(
    name: &'static str,
    phase: F,
) -> StartupPhaseReport
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<(), E>>,
    E: Into<PhaseError>,
{
    let policy = StartupPhaseFailurePolicy::Optional;
    async move {
        aster_forge_logging::debug!("starting startup phase");
        let started_at = Instant::now();
        let status = match phase().await {
            Ok(()) => StartupPhaseStatus::Succeeded,
            Err(error) => StartupPhaseStatus::SkippedAfterFailure(Arc::from(error.into())),
        };
        let duration = started_at.elapsed();
        log_startup_phase_status(duration, &status);

        StartupPhaseReport {
            name,
            failure_policy: policy,
            status,
            duration,
        }
    }
    .instrument(startup_phase_span(name, policy))
    .await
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
        Self { phases }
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
            _ => None,
        })
    }

    /// Returns whether any phase reported an error.
    #[must_use]
    pub fn has_failures(&self) -> bool {
        self.phases.iter().any(|phase| phase.status.is_failure())
    }
}

struct RegisteredStartupPhase {
    name: &'static str,
    failure_policy: StartupPhaseFailurePolicy,
    phase: Box<StartupPhaseFn>,
}

/// Ordered startup phase coordinator.
///
/// The coordinator owns phase ordering, failure policy handling, duration collection, and tracing.
/// Product crates provide closures for the actual startup work and decide how to map report data
/// into their own diagnostics or admin surfaces.
#[derive(Default)]
pub struct StartupCoordinator {
    phases: Vec<RegisteredStartupPhase>,
}

impl StartupCoordinator {
    /// Creates an empty startup coordinator.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a required startup phase.
    pub fn required<F, Fut>(&mut self, name: &'static str, phase: F) -> &mut Self
    where
        F: FnMut() -> Fut + Send + 'static,
        Fut: Future<Output = Result<(), PhaseError>> + Send + 'static,
    {
        self.phase(name, StartupPhaseFailurePolicy::Required, phase)
    }

    /// Registers an optional startup phase.
    pub fn optional<F, Fut>(&mut self, name: &'static str, phase: F) -> &mut Self
    where
        F: FnMut() -> Fut + Send + 'static,
        Fut: Future<Output = Result<(), PhaseError>> + Send + 'static,
    {
        self.phase(name, StartupPhaseFailurePolicy::Optional, phase)
    }

    /// Registers a startup phase with an explicit failure policy.
    pub fn phase<F, Fut>(
        &mut self,
        name: &'static str,
        failure_policy: StartupPhaseFailurePolicy,
        mut phase: F,
    ) -> &mut Self
    where
        F: FnMut() -> Fut + Send + 'static,
        Fut: Future<Output = Result<(), PhaseError>> + Send + 'static,
    {
        self.phases.push(RegisteredStartupPhase {
            name,
            failure_policy,
            phase: Box::new(move || Box::pin(phase())),
        });
        self
    }

    /// Runs registered phases in order.
    ///
    /// Required phase failures stop later phases. Optional phase failures are logged and included in
    /// the report while later phases continue.
    /// Callback construction and polling panics follow the same required/optional policy. This
    /// lets the runtime clean up components that started before a product startup hook panicked.
    pub async fn run(&mut self) -> StartupReport {
        let mut reports = Vec::with_capacity(self.phases.len());

        for phase in &mut self.phases {
            let span = startup_phase_span(phase.name, phase.failure_policy);
            let (status, duration) = async {
                aster_forge_logging::debug!("starting startup phase");
                let started_at = Instant::now();
                let result = AssertUnwindSafe(async { (phase.phase)().await })
                    .catch_unwind()
                    .await
                    .unwrap_or_else(|_| Err(PhasePanicked.into()));
                let duration = started_at.elapsed();
                let status = match result {
                    Ok(()) => StartupPhaseStatus::Succeeded,
                    Err(error) if phase.failure_policy == StartupPhaseFailurePolicy::Optional => {
                        StartupPhaseStatus::SkippedAfterFailure(Arc::from(error))
                    }
                    Err(error) => StartupPhaseStatus::Failed(Arc::from(error)),
                };
                log_startup_phase_status(duration, &status);
                (status, duration)
            }
            .instrument(span)
            .await;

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

        StartupReport::new(reports)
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

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::{
        RuntimeTempDirError, RuntimeTempScopeProblem, StartupCoordinator,
        StartupPhaseFailurePolicy, StartupPhaseStatus, create_runtime_temp_dir_guard,
        ensure_runtime_temp_dir, run_optional_startup_phase, run_required_startup_phase,
    };
    use crate::{PhaseError, PhasePanicked};

    static TEMP_ID: AtomicU64 = AtomicU64::new(0);

    #[tokio::test]
    async fn ensure_runtime_temp_dir_creates_runtime_namespace() {
        let root = std::env::temp_dir().join(format!(
            "aster-forge-runtime-dirs-{}-{}",
            std::process::id(),
            TEMP_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let root = root.to_string_lossy().to_string();

        let runtime_dir = ensure_runtime_temp_dir(&root)
            .await
            .expect("runtime temp dir should be created");

        assert_eq!(
            runtime_dir,
            aster_forge_utils::paths::runtime_temp_dir(&root)
        );
        assert!(Path::new(&runtime_dir).is_dir());
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn create_runtime_temp_dir_guard_creates_scope_local_directory_and_cleans_on_drop() {
        let root = std::env::temp_dir().join(format!(
            "aster-forge-runtime-guard-{}-{}",
            std::process::id(),
            TEMP_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let root = root.to_string_lossy().to_string();
        let guarded_path;

        {
            let guard = create_runtime_temp_dir_guard(&root, "thumbnail", "test runtime temp dir")
                .await
                .expect("runtime temp dir guard should be created");
            guarded_path = guard.path().to_path_buf();

            assert!(guarded_path.is_dir());
            assert!(guarded_path.starts_with(aster_forge_utils::paths::runtime_temp_dir(&root)));
            assert!(guarded_path.parent().is_some_and(|parent| {
                parent.ends_with(aster_forge_utils::paths::join_path(
                    &aster_forge_utils::paths::runtime_temp_dir(&root),
                    "thumbnail",
                ))
            }));
        }

        assert!(!guarded_path.exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn create_runtime_temp_dir_guard_rejects_path_like_scope() {
        let Err(error) = create_runtime_temp_dir_guard("target/tmp", "../bad", "test").await else {
            panic!("path-like scope should be rejected");
        };

        assert!(matches!(
            error,
            RuntimeTempDirError::InvalidScope {
                problem: RuntimeTempScopeProblem::InvalidCharacter
            }
        ));
        assert!(!error.to_string().contains("bad"), "{error}");
        let Err(error) = create_runtime_temp_dir_guard("target/tmp", "", "test").await else {
            panic!("an empty scope should be rejected");
        };
        assert!(matches!(
            error,
            RuntimeTempDirError::InvalidScope {
                problem: RuntimeTempScopeProblem::Empty
            }
        ));
    }

    #[tokio::test]
    async fn startup_coordinator_runs_required_phases_in_order() {
        let mut coordinator = StartupCoordinator::new();
        coordinator
            .required("database", || async { Ok(()) })
            .required("cache", || async { Ok(()) });

        let report = coordinator.run().await;

        assert_eq!(coordinator.len(), 2);
        assert!(!report.has_failures());
        assert!(!report.aborted());
        assert_eq!(report.phases[0].name, "database");
        assert_eq!(report.phases[1].name, "cache");
    }

    #[derive(Debug, thiserror::Error)]
    #[error("test database unavailable")]
    struct TestDatabaseError {
        #[source]
        source: std::io::Error,
    }

    fn connect_test_database() -> Result<(), TestDatabaseError> {
        Err(TestDatabaseError {
            source: std::io::Error::from(std::io::ErrorKind::ConnectionRefused),
        })
    }

    #[tokio::test]
    async fn startup_coordinator_aborts_after_required_failure() {
        let mut coordinator = StartupCoordinator::new();
        coordinator
            .required("database", || async {
                connect_test_database()?;
                Ok(())
            })
            .required("cache", || async { Ok(()) });

        let report = coordinator.run().await;

        assert!(report.has_failures());
        assert!(report.aborted());
        assert_eq!(report.phases.len(), 1);
        let StartupPhaseStatus::Failed(error) = &report.phases[0].status else {
            panic!("required phase should fail");
        };
        // The phase returned its typed error with `?`; the report keeps the type and its chain.
        let error = error
            .downcast_ref::<TestDatabaseError>()
            .expect("report keeps the original error type");
        assert_eq!(error.source.kind(), std::io::ErrorKind::ConnectionRefused);
        assert!(
            std::error::Error::source(error)
                .and_then(|source| source.downcast_ref::<std::io::Error>())
                .is_some()
        );
    }

    #[tokio::test]
    async fn startup_coordinator_continues_after_optional_failure() {
        let mut coordinator = StartupCoordinator::new();
        coordinator
            .optional("metrics", || async { Err("prometheus unavailable".into()) })
            .required("database", || async { Ok(()) });

        let report = coordinator.run().await;

        assert!(report.has_failures());
        assert!(!report.aborted());
        assert_eq!(report.phases.len(), 2);
        assert!(matches!(
            &report.phases[0].status,
            StartupPhaseStatus::SkippedAfterFailure(error)
                if error.to_string() == "prometheus unavailable"
        ));
        assert!(report.phases[1].status.is_success());
    }

    #[tokio::test]
    async fn startup_coordinator_records_panics_as_typed_errors() {
        let mut coordinator = StartupCoordinator::new();
        coordinator.required("database", || async { panic!("startup hook failed") });

        let report = coordinator.run().await;

        assert!(report.aborted());
        assert!(
            report.phases[0]
                .status
                .error()
                .is_some_and(<dyn std::error::Error + Send + Sync>::is::<PhasePanicked>)
        );
    }

    #[tokio::test]
    async fn run_required_startup_phase_returns_product_value() {
        let outcome = run_required_startup_phase("build_state", || async {
            Ok::<_, std::io::Error>("state")
        })
        .await
        .expect("phase should succeed");

        assert_eq!(outcome.value, "state");
        assert_eq!(outcome.report.name, "build_state");
        assert!(outcome.report.status.is_success());
        assert_eq!(
            outcome.report.failure_policy,
            StartupPhaseFailurePolicy::Required
        );
    }

    #[tokio::test]
    async fn run_required_startup_phase_preserves_product_error() {
        let error = run_required_startup_phase("build_state", || async {
            Err::<(), _>(std::io::Error::other("database unavailable"))
        })
        .await
        .expect_err("phase should return product error");

        let error = error
            .downcast::<std::io::Error>()
            .expect("the product's own error type");
        assert_eq!(error.to_string(), "database unavailable");
    }

    #[tokio::test]
    async fn run_required_startup_phase_accepts_a_phase_error() {
        let error = run_required_startup_phase("build_state", || async {
            Err::<(), PhaseError>(PhasePanicked.into())
        })
        .await
        .expect_err("phase should return its error");

        assert!(error.is::<PhasePanicked>());
    }

    #[tokio::test]
    async fn run_optional_startup_phase_reports_failure_without_returning_error() {
        let report = run_optional_startup_phase("metrics", || async {
            Err::<(), _>("prometheus unavailable")
        })
        .await;

        assert_eq!(report.name, "metrics");
        assert_eq!(report.failure_policy, StartupPhaseFailurePolicy::Optional);
        assert!(matches!(
            &report.status,
            StartupPhaseStatus::SkippedAfterFailure(error)
                if error.to_string() == "prometheus unavailable"
        ));
    }
}
