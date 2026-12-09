//! Registering health checks (scopes, options, requirement) and running them
//! ([`HealthCheckRegistry`]).

use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::time::{Duration, Instant};

use futures::FutureExt;
use futures::future::join_all;

use super::{
    HealthCheckDescriptor, HealthCheckOptions, HealthCheckRegistry, HealthCheckRegistryBuilder,
    HealthCheckRequirement, HealthCheckScope, HealthCheckScopes, HealthComponentDetail,
    HealthComponentDetailValue, HealthComponentReport, HealthMetricsRecorder, HealthStatus,
    SystemHealthReport,
};
use super::{duration_millis_display_value, duration_seconds, saturating_duration_millis};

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

impl RegisteredHealthCheck {
    fn descriptor(&self) -> HealthCheckDescriptor {
        HealthCheckDescriptor {
            name: self.name,
            requirement: self.options.requirement,
            timeout: self.options.timeout,
            scopes: self.options.scopes,
        }
    }
}

/// Builder for health check registries with shared defaults.
#[derive(Default)]
pub struct HealthCheckRegistryBuilder {
    default_timeout: Option<Duration>,
    default_scopes: HealthCheckScopes,
    registry: HealthCheckRegistry,
}

impl HealthCheckRegistryBuilder {
    /// Creates an empty registry builder.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the default timeout used by [`Self::register_required`] and
    /// [`Self::register_optional`].
    #[must_use]
    pub const fn default_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.default_timeout = timeout;
        self
    }

    /// Sets the default scope membership used by [`Self::register_required`]
    /// and [`Self::register_optional`].
    #[must_use]
    pub const fn default_scopes(mut self, scopes: HealthCheckScopes) -> Self {
        self.default_scopes = scopes;
        self
    }

    /// Registers a required check using builder defaults.
    pub fn register_required<F, Fut>(&mut self, name: &'static str, check: F) -> &mut Self
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = HealthComponentReport> + Send + 'static,
    {
        self.registry.register_with_options(
            name,
            HealthCheckOptions::required(self.default_timeout).with_scopes(self.default_scopes),
            check,
        );
        self
    }

    /// Registers an optional check using builder defaults.
    pub fn register_optional<F, Fut>(&mut self, name: &'static str, check: F) -> &mut Self
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = HealthComponentReport> + Send + 'static,
    {
        self.registry.register_with_options(
            name,
            HealthCheckOptions::optional(self.default_timeout).with_scopes(self.default_scopes),
            check,
        );
        self
    }

    /// Registers a check with explicit options.
    pub fn register_with_options<F, Fut>(
        &mut self,
        name: &'static str,
        options: HealthCheckOptions,
        check: F,
    ) -> &mut Self
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = HealthComponentReport> + Send + 'static,
    {
        self.registry.register_with_options(name, options, check);
        self
    }

    /// Consumes the builder and returns the registry.
    #[must_use]
    pub fn build(self) -> HealthCheckRegistry {
        self.registry
    }
}

/// Registry and concurrent runner for product-provided health checks.
///
/// The registry owns scope selection, timeout handling, panic-to-report
/// conversion, concurrent execution, registration-order output, and aggregate
/// status calculation. Product code owns the actual probe logic and should
/// return a `HealthComponentReport` with product-specific diagnostics.
#[derive(Default)]
pub struct HealthCheckRegistry {
    checks: Vec<RegisteredHealthCheck>,
}

impl HealthCheckRegistry {
    /// Creates an empty health check registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a registry and applies one registration function.
    ///
    /// This is the lightweight path for product code that only needs to run
    /// health probes. Use [`RuntimeComponentRegistry`](crate::RuntimeComponentRegistry)
    /// only when the caller also needs component metadata or shutdown phases.
    pub fn configured<F>(configure: F) -> Self
    where
        F: FnOnce(&mut Self),
    {
        let mut registry = Self::new();
        registry.configure(configure);
        registry
    }

    /// Applies one registration function and returns the registry.
    ///
    /// The shape intentionally mirrors Actix Web's `configure` pattern, so
    /// subsystem modules can expose small registration functions without owning
    /// the root registry.
    pub fn configure<F>(&mut self, configure: F) -> &mut Self
    where
        F: FnOnce(&mut Self),
    {
        configure(self);
        self
    }

    /// Registers a health check with full options.
    ///
    /// `name` is also used for timeout and panic reports. The check future
    /// should return a component report with the same stable name.
    pub fn register_with_options<F, Fut>(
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

    /// Registers a required health check.
    pub fn register_required<F, Fut>(
        &mut self,
        name: &'static str,
        timeout: Option<Duration>,
        check: F,
    ) -> &mut Self
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = HealthComponentReport> + Send + 'static,
    {
        self.register_with_options(name, HealthCheckOptions::required(timeout), check)
    }

    /// Registers an optional health check.
    pub fn register_optional<F, Fut>(
        &mut self,
        name: &'static str,
        timeout: Option<Duration>,
        check: F,
    ) -> &mut Self
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = HealthComponentReport> + Send + 'static,
    {
        self.register_with_options(name, HealthCheckOptions::optional(timeout), check)
    }

    /// Runs registered checks concurrently and returns an aggregate report.
    ///
    /// Component reports are returned in registration order even though checks
    /// run concurrently.
    pub async fn run(&self) -> SystemHealthReport {
        self.run_selected(|_| true).await
    }

    /// Runs only checks registered for `scope`.
    pub async fn run_scope(&self, scope: HealthCheckScope) -> SystemHealthReport {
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

    /// Returns how many health checks are registered.
    #[must_use]
    pub fn len(&self) -> usize {
        self.checks.len()
    }

    /// Returns whether no health checks are registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.checks.is_empty()
    }

    /// Returns registered check descriptors in registration order.
    pub fn descriptors(&self) -> Vec<HealthCheckDescriptor> {
        self.checks
            .iter()
            .map(RegisteredHealthCheck::descriptor)
            .collect()
    }

    /// Returns registered descriptors that belong to `scope`.
    pub fn descriptors_for_scope(&self, scope: HealthCheckScope) -> Vec<HealthCheckDescriptor> {
        self.checks
            .iter()
            .filter(|check| check.options.scopes.contains(scope))
            .map(RegisteredHealthCheck::descriptor)
            .collect()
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
