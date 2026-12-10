//! Registering health checks (scopes, options, requirement) and running them
//! ([`HealthCheckRegistry`]).

use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::time::{Duration, Instant};

use futures::FutureExt;
use futures::future::join_all;

use super::saturating_duration_millis;
use super::{HealthComponentReport, HealthStatus, SystemHealthReport};

type HealthCheckFuture = Pin<Box<dyn Future<Output = HealthComponentReport> + Send>>;
type HealthCheckFn = dyn Fn() -> HealthCheckFuture + Send + Sync;

/// Runtime view used when selecting which registered checks to run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HealthCheckScope {
    /// Minimal process liveness checks.
    Liveness,
    /// Readiness checks used by load balancers and orchestrators.
    Readiness,
    /// Full diagnostic checks used by admin pages and runtime tasks.
    Diagnostics,
}

impl HealthCheckScope {
    /// Returns the stable lowercase wire value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Liveness => "liveness",
            Self::Readiness => "readiness",
            Self::Diagnostics => "diagnostics",
        }
    }
}

/// Scope membership for a registered health check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HealthCheckScopes {
    liveness: bool,
    readiness: bool,
    diagnostics: bool,
}

impl HealthCheckScopes {
    /// Includes the check in every health scope.
    #[must_use]
    pub const fn all() -> Self {
        Self {
            liveness: true,
            readiness: true,
            diagnostics: true,
        }
    }

    /// Includes the check only in liveness runs.
    #[must_use]
    pub const fn liveness() -> Self {
        Self {
            liveness: true,
            readiness: false,
            diagnostics: false,
        }
    }

    /// Includes the check only in readiness runs.
    #[must_use]
    pub const fn readiness() -> Self {
        Self {
            liveness: false,
            readiness: true,
            diagnostics: false,
        }
    }

    /// Includes the check only in diagnostics runs.
    #[must_use]
    pub const fn diagnostics() -> Self {
        Self {
            liveness: false,
            readiness: false,
            diagnostics: true,
        }
    }

    /// Includes the check in readiness and diagnostics runs.
    #[must_use]
    pub const fn readiness_and_diagnostics() -> Self {
        Self {
            liveness: false,
            readiness: true,
            diagnostics: true,
        }
    }

    /// Returns whether this set includes `scope`.
    #[must_use]
    pub const fn contains(self, scope: HealthCheckScope) -> bool {
        match scope {
            HealthCheckScope::Liveness => self.liveness,
            HealthCheckScope::Readiness => self.readiness,
            HealthCheckScope::Diagnostics => self.diagnostics,
        }
    }
}

impl Default for HealthCheckScopes {
    fn default() -> Self {
        Self::all()
    }
}

/// Requirement level for a registered health check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HealthCheckRequirement {
    /// Framework-level failures should make the component unhealthy.
    Required,
    /// Framework-level failures should make the component degraded.
    Optional,
}

impl HealthCheckRequirement {
    const fn runtime_failure_status(self) -> HealthStatus {
        match self {
            Self::Required => HealthStatus::Unhealthy,
            Self::Optional => HealthStatus::Degraded,
        }
    }
}

/// Options applied to a registered health check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HealthCheckOptions {
    /// Whether framework-level failures make the component unhealthy or degraded.
    pub requirement: HealthCheckRequirement,
    /// Optional per-component timeout.
    pub timeout: Option<Duration>,
    /// Health scopes that should include this check.
    pub scopes: HealthCheckScopes,
}

impl HealthCheckOptions {
    /// Creates required-check options.
    #[must_use]
    pub const fn required(timeout: Option<Duration>) -> Self {
        Self {
            requirement: HealthCheckRequirement::Required,
            timeout,
            scopes: HealthCheckScopes::all(),
        }
    }

    /// Creates optional-check options.
    #[must_use]
    pub const fn optional(timeout: Option<Duration>) -> Self {
        Self {
            requirement: HealthCheckRequirement::Optional,
            timeout,
            scopes: HealthCheckScopes::all(),
        }
    }

    /// Returns options with a different timeout.
    #[must_use]
    pub const fn with_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.timeout = timeout;
        self
    }

    /// Returns options with different scope membership.
    #[must_use]
    pub const fn with_scopes(mut self, scopes: HealthCheckScopes) -> Self {
        self.scopes = scopes;
        self
    }
}

impl Default for HealthCheckOptions {
    fn default() -> Self {
        Self::required(None)
    }
}

/// Static description of a registered health check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HealthCheckDescriptor {
    /// Stable component name, such as `database`, `cache`, or `storage`.
    pub name: &'static str,
    /// Whether framework-level failures make the component unhealthy or degraded.
    pub requirement: HealthCheckRequirement,
    /// Optional per-component timeout.
    pub timeout: Option<Duration>,
    /// Health scopes that include this check.
    pub scopes: HealthCheckScopes,
}

struct RegisteredHealthCheck {
    name: &'static str,
    options: HealthCheckOptions,
    check: Box<HealthCheckFn>,
}

/// Registry and concurrent runner for product-provided health checks.
///
/// The registry owns scope selection, timeout handling, panic-to-report
/// conversion, concurrent execution, registration-order output, and aggregate
/// status calculation. Product code owns the actual probe logic and should
/// return a `HealthComponentReport` with product-specific diagnostics.
#[derive(Default)]
pub(crate) struct HealthCheckRegistry {
    checks: Vec<RegisteredHealthCheck>,
}

impl HealthCheckRegistry {
    /// Registers a health check.
    ///
    /// `name` is also used for timeout and panic reports. The check future
    /// should return a component report with the same stable name.
    pub(crate) fn register<F, Fut>(
        &mut self,
        name: &'static str,
        options: HealthCheckOptions,
        check: F,
    ) -> &mut Self
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = HealthComponentReport> + Send + 'static,
    {
        self.checks.push(RegisteredHealthCheck {
            name,
            options,
            check: Box::new(move || Box::pin(check())),
        });
        self
    }

    /// Runs only checks registered for `scope`.
    pub(crate) async fn run_scope(&self, scope: HealthCheckScope) -> SystemHealthReport {
        self.run_selected(|check| check.options.scopes.contains(scope))
            .await
    }

    async fn run_selected<F>(&self, include: F) -> SystemHealthReport
    where
        F: Fn(&RegisteredHealthCheck) -> bool,
    {
        let started = Instant::now();
        let futures = self
            .checks
            .iter()
            .filter(|check| include(check))
            .map(run_registered_check);
        let components = join_all(futures).await;

        SystemHealthReport::with_duration(components, started.elapsed())
    }
}

async fn run_registered_check(check: &RegisteredHealthCheck) -> HealthComponentReport {
    let started = Instant::now();
    let outcome = AssertUnwindSafe(async {
        let future = (check.check)();
        match check.options.timeout {
            Some(timeout) => match tokio::time::timeout(timeout, future).await {
                Ok(component) => Ok(component),
                Err(_) => Err(timeout),
            },
            None => Ok(future.await),
        }
    })
    .catch_unwind()
    .await;
    let duration = started.elapsed();

    match outcome {
        Ok(Ok(component)) => {
            if component.duration.is_some() {
                component
            } else {
                component.with_duration(duration)
            }
        }
        Ok(Err(timeout)) => {
            aster_forge_logging::debug!(
                check = check.name,
                outcome = "timed_out",
                elapsed_ms = saturating_duration_millis(duration),
                "health check did not finish in time"
            );
            timeout_component(check.name, check.options.requirement, timeout)
                .with_duration(duration)
        }
        Err(_) => {
            aster_forge_logging::debug!(
                check = check.name,
                outcome = "panicked",
                elapsed_ms = saturating_duration_millis(duration),
                "health check panicked"
            );
            runtime_failure_component(
                check.name,
                check.options.requirement,
                "health check panicked",
            )
            .with_duration(duration)
        }
    }
}

fn timeout_component(
    name: &'static str,
    requirement: HealthCheckRequirement,
    timeout: Duration,
) -> HealthComponentReport {
    let message = format!("health check timed out after {}ms", timeout.as_millis());
    runtime_failure_component(name, requirement, message)
}

fn runtime_failure_component(
    name: &'static str,
    requirement: HealthCheckRequirement,
    message: impl Into<String>,
) -> HealthComponentReport {
    match requirement.runtime_failure_status() {
        HealthStatus::Healthy => HealthComponentReport::healthy(name, message),
        HealthStatus::Degraded => HealthComponentReport::degraded(name, message),
        HealthStatus::Unhealthy => HealthComponentReport::unhealthy(name, message),
    }
}
