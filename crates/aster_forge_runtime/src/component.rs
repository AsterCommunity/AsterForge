//! Runtime component registration primitives.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::shutdown::run_logged_shutdown_phase;
use crate::{
    HealthCheckDescriptor, HealthCheckOptions, HealthCheckRegistry, HealthCheckScope,
    HealthComponentReport, PhaseError, ShutdownReport, StartupCoordinator,
    StartupPhaseFailurePolicy, StartupReport, SystemHealthReport,
};

type RuntimeShutdownFuture = Pin<Box<dyn Future<Output = Result<(), PhaseError>> + Send>>;
type RuntimeShutdownPhaseFn = dyn FnMut() -> RuntimeShutdownFuture + Send;

/// A runtime component: what `AsterRuntime::builder().component(..)` and
/// [`RuntimeComponentRegistry::register_bundle`] take, the one way to add one (#608).
///
/// Forge's components (`DatabaseRuntimeComponent`, `aster_forge_tasks::BackgroundTaskComponent`,
/// `aster_forge_audit::AuditComponent`, ...) implement it, and so does a closure
/// `|registry: &mut RuntimeComponentRegistry| { .. }`. A component that runs work takes the
/// runtime's shutdown token from [`RuntimeComponentRegistry::shutdown_token`].
///
/// A product may implement it, but only the registry calls [`Self::register`]: its
/// [`Registration`] argument cannot be built outside this crate, so a bundle is never registered
/// around the registry's own path.
///
/// ```compile_fail,E0451
/// use aster_forge_runtime::{Registration, RuntimeComponentBundle, RuntimeComponentRegistry};
///
/// let mut registry = RuntimeComponentRegistry::new();
/// let bundle = |_: &mut RuntimeComponentRegistry| {};
/// bundle.register(&mut registry, Registration { _private: () });
/// ```
pub trait RuntimeComponentBundle {
    /// Registers this bundle into the runtime component registry. Called by the registry only.
    fn register(self, registry: &mut RuntimeComponentRegistry, registration: Registration);
}

/// The registry's proof that it is the one calling [`RuntimeComponentBundle::register`]: only
/// this crate builds one. An implementation registers nested bundles with
/// [`RuntimeComponentRegistry::register_bundle`]; it may pass the value it received on to an
/// inner bundle, but only within that one registration.
#[derive(Debug)]
pub struct Registration {
    _private: (),
}

impl<F> RuntimeComponentBundle for F
where
    F: FnOnce(&mut RuntimeComponentRegistry),
{
    fn register(self, registry: &mut RuntimeComponentRegistry, _: Registration) {
        self(registry);
    }
}

/// Broad category for a registered runtime component.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeComponentKind {
    /// Core process-level component.
    Core,
    /// Database or database connection pool component.
    Database,
    /// Cache component.
    Cache,
    /// Object storage or file storage component.
    Storage,
    /// Mail sender, outbox, or delivery component.
    Mail,
    /// Background task scheduler or worker component.
    Tasks,
    /// External authentication connector component.
    ExternalAuth,
    /// Product-specific component that does not fit another shared kind.
    Product,
}

impl RuntimeComponentKind {
    /// Returns a stable lowercase wire value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Core => "core",
            Self::Database => "database",
            Self::Cache => "cache",
            Self::Storage => "storage",
            Self::Mail => "mail",
            Self::Tasks => "tasks",
            Self::ExternalAuth => "external_auth",
            Self::Product => "product",
        }
    }
}

/// Static shutdown metadata for a registered component.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuntimeShutdownDescriptor {
    /// Stable shutdown phase name.
    pub phase_name: &'static str,
    /// Optional phase timeout.
    pub timeout: Option<Duration>,
}

/// Static startup metadata for a registered component.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuntimeStartupDescriptor {
    /// Stable startup phase name.
    pub phase_name: &'static str,
    /// Failure policy used by this startup phase.
    pub failure_policy: StartupPhaseFailurePolicy,
}

/// Static metadata for a registered runtime component.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeComponentDescriptor {
    /// Stable component name.
    pub name: &'static str,
    /// Broad component category.
    pub kind: RuntimeComponentKind,
    /// Stable names of components this component depends on. The dependency graph orders
    /// shutdown only: each named component runs its shutdown phases before this component,
    /// so this names what must stop while this component still runs. Startup is unaffected —
    /// it runs phases in registration order, never in dependency order.
    pub dependencies: Vec<&'static str>,
    /// Registered startup phases owned by this component.
    pub startup: Vec<RuntimeStartupDescriptor>,
    /// Registered health checks owned by this component.
    pub health_checks: Vec<HealthCheckDescriptor>,
    /// Registered shutdown phases owned by this component.
    pub shutdown: Vec<RuntimeShutdownDescriptor>,
}

impl RuntimeComponentDescriptor {
    fn new(name: &'static str) -> Self {
        Self {
            name,
            kind: RuntimeComponentKind::Product,
            dependencies: Vec::new(),
            startup: Vec::new(),
            health_checks: Vec::new(),
            shutdown: Vec::new(),
        }
    }
}

/// Component dependency graph validation error.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RuntimeComponentGraphError {
    /// A component depends on a component that was never registered.
    #[error("runtime component '{component}' depends on missing component '{dependency}'")]
    MissingDependency {
        /// Component declaring the dependency.
        component: &'static str,
        /// Missing dependency component name.
        dependency: &'static str,
    },
    /// Component dependencies contain a cycle.
    #[error("runtime component dependency cycle detected: {}", .cycle.join(" -> "))]
    Cycle {
        /// The components on the cycle, the first repeated at the end.
        cycle: Vec<&'static str>,
    },
    /// One component registered the same shutdown phase name twice, almost always a duplicated
    /// registration. The second registration was refused.
    #[error("runtime component '{component}' registered shutdown phase '{phase}' twice")]
    DuplicateShutdownPhase {
        /// Component that registered the phase.
        component: &'static str,
        /// The phase name registered twice.
        phase: &'static str,
    },
}

struct RuntimeComponentShutdownPhase {
    component_name: &'static str,
    phase_name: &'static str,
    timeout: Option<Duration>,
    phase: Box<RuntimeShutdownPhaseFn>,
}

/// Registry for runtime component metadata and lifecycle hooks.
///
/// The component registry ties together the reusable runtime registries that
/// already live in this crate. It lets product crates describe subsystems once, then attach
/// health checks and shutdown phases without duplicating central dispatch
/// tables. Product crates still own resource construction, application state
/// assembly, business-specific startup ordering, and how reports are exposed.
///
/// Component dependencies are enforced by the registry when it
/// runs component-owned shutdown phases.
#[derive(Default)]
pub struct RuntimeComponentRegistry {
    components: Vec<RuntimeComponentDescriptor>,
    startup: StartupCoordinator,
    health: HealthCheckRegistry,
    shutdown: Vec<RuntimeComponentShutdownPhase>,
    /// The first registration refused while registering, reported by [`Self::validate`].
    registration_error: Option<RuntimeComponentGraphError>,
    /// The token the components' work stops on: the runtime's shutdown token.
    shutdown_token: CancellationToken,
}

impl RuntimeComponentRegistry {
    /// Creates an empty component registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers one product-owned component bundle.
    pub fn register_bundle<B>(&mut self, bundle: B) -> &mut Self
    where
        B: RuntimeComponentBundle,
    {
        bundle.register(self, Registration { _private: () });
        self
    }

    /// The shutdown token of the runtime the components belong to: cancelled when the service
    /// stops (a termination signal, the service ending, a startup abort). A component that runs
    /// work stops it on this token; it is the only way to get it. A bare registry has a token of
    /// its own that nothing cancels: use one only to test the component graph or health checks,
    /// since work registered there never stops.
    #[must_use]
    pub fn shutdown_token(&self) -> CancellationToken {
        self.shutdown_token.clone()
    }

    /// A registry whose components stop on `shutdown_token`.
    pub(crate) fn with_shutdown_token(shutdown_token: CancellationToken) -> Self {
        Self {
            shutdown_token,
            ..Self::default()
        }
    }

    /// Returns a builder for `name`, creating the component when needed.
    pub fn component(&mut self, name: &'static str) -> RuntimeComponentBuilder<'_> {
        let index = if let Some(index) = self
            .components
            .iter()
            .position(|component| component.name == name)
        {
            index
        } else {
            let index = self.components.len();
            self.components.push(RuntimeComponentDescriptor::new(name));
            index
        };

        RuntimeComponentBuilder {
            registry: self,
            index,
        }
    }

    /// Returns registered component descriptors in registration order.
    #[must_use]
    pub fn descriptors(&self) -> &[RuntimeComponentDescriptor] {
        &self.components
    }

    /// Returns one descriptor by component name.
    #[must_use]
    pub fn descriptor(&self, name: &str) -> Option<&RuntimeComponentDescriptor> {
        self.components
            .iter()
            .find(|component| component.name == name)
    }

    /// Runs health checks registered for `scope`.
    pub async fn run_health(&mut self, scope: HealthCheckScope) -> SystemHealthReport {
        self.health.run_scope(scope).await
    }

    /// Runs registered startup phases, interruptible by a termination signal.
    pub(crate) async fn startup(&mut self, shutdown: &CancellationToken) -> StartupReport {
        self.startup.run(shutdown).await
    }

    /// Validates the registrations and that the component dependency graph is resolvable.
    ///
    /// # Errors
    ///
    /// Returns an error when a registration was refused (a component registered the same
    /// shutdown phase twice), a dependency is missing, or the component graph contains a cycle.
    pub fn validate(&self) -> Result<(), RuntimeComponentGraphError> {
        if let Some(error) = &self.registration_error {
            return Err(error.clone());
        }
        let descriptor_by_name = self
            .components
            .iter()
            .map(|component| (component.name, component))
            .collect::<HashMap<_, _>>();

        for component in &self.components {
            for dependency in &component.dependencies {
                if !descriptor_by_name.contains_key(dependency) {
                    return Err(RuntimeComponentGraphError::MissingDependency {
                        component: component.name,
                        dependency,
                    });
                }
            }
        }

        let mut visiting = Vec::new();
        let mut visited = HashSet::new();
        for component in &self.components {
            Self::validate_component_dependencies(
                component.name,
                &descriptor_by_name,
                &mut visiting,
                &mut visited,
            )?;
        }

        Ok(())
    }

    fn validate_component_dependencies(
        component_name: &'static str,
        descriptor_by_name: &HashMap<&'static str, &RuntimeComponentDescriptor>,
        visiting: &mut Vec<&'static str>,
        visited: &mut HashSet<&'static str>,
    ) -> Result<(), RuntimeComponentGraphError> {
        if visited.contains(component_name) {
            return Ok(());
        }
        if let Some(position) = visiting
            .iter()
            .position(|visiting_name| *visiting_name == component_name)
        {
            let mut cycle: Vec<_> = visiting.iter().skip(position).copied().collect();
            cycle.push(component_name);
            return Err(RuntimeComponentGraphError::Cycle { cycle });
        }

        visiting.push(component_name);
        if let Some(descriptor) = descriptor_by_name.get(component_name) {
            for dependency in &descriptor.dependencies {
                Self::validate_component_dependencies(
                    dependency,
                    descriptor_by_name,
                    visiting,
                    visited,
                )?;
            }
        }
        visiting.pop();
        visited.insert(component_name);
        Ok(())
    }

    /// Runs registered shutdown phases in component dependency order.
    ///
    /// Only components that started are shut down: a component without startup phases, or a
    /// component whose at least one startup phase began executing during [`Self::startup`].
    /// Components whose startup phases never began — because startup was cancelled or an earlier
    /// required phase aborted before reaching them — are skipped, and their phases are absent
    /// from the report. A started component still runs its shutdown phases when only some of its
    /// startup phases ran; its shutdown phases must tolerate its later startup phases not having
    /// run. A registry whose startup never ran shuts down only the components without startup
    /// phases.
    ///
    /// A component's dependencies run before that component when both sides
    /// have shutdown phases. Multiple phases registered by one component run in
    /// registration order. Dependencies without shutdown phases are kept as
    /// descriptor metadata and do not block execution. Cycles are reported as
    /// warnings and the registry still makes best-effort progress without
    /// executing a phase more than once.
    /// Phase construction, polling, and completion/timeout destruction panics become failed
    /// phase reports, so later drain and dependency-close phases still run. Panic payloads are
    /// not copied into the public report.
    pub(crate) async fn shutdown(&mut self) -> ShutdownReport {
        let order: Vec<usize> = self
            .shutdown_order()
            .into_iter()
            .filter(|&index| {
                self.shutdown
                    .get(index)
                    .is_none_or(|phase| self.component_started(phase.component_name))
            })
            .collect();
        let mut reports = Vec::with_capacity(order.len());
        for index in order {
            // `shutdown_order` yields each index of `self.shutdown` once.
            let Some(registered) = self.shutdown.get_mut(index) else {
                aster_forge_logging::debug!(
                    phase_index = index,
                    "shutdown order named a phase that is not registered; it was skipped"
                );
                continue;
            };
            reports.push(
                run_logged_shutdown_phase(
                    registered.phase_name,
                    registered.timeout,
                    &mut registered.phase,
                )
                .await,
            );
        }

        ShutdownReport::new(reports)
    }

    /// Whether `component`'s shutdown phases run: components without startup phases always shut
    /// down (their resources exist from registration); a component with startup phases shuts
    /// down once any of them began executing.
    fn component_started(&self, component: &'static str) -> bool {
        self.components
            .iter()
            .find(|descriptor| descriptor.name == component)
            .is_none_or(|descriptor| {
                descriptor.startup.is_empty() || self.startup.component_started(component)
            })
    }

    fn shutdown_order(&self) -> Vec<usize> {
        let mut phase_indices_by_component: HashMap<&'static str, Vec<usize>> = HashMap::new();
        for (index, phase) in self.shutdown.iter().enumerate() {
            phase_indices_by_component
                .entry(phase.component_name)
                .or_default()
                .push(index);
        }
        let descriptor_by_name = self
            .components
            .iter()
            .map(|component| (component.name, component))
            .collect::<HashMap<_, _>>();
        let mut visiting = HashSet::new();
        let mut visited = HashSet::new();
        let mut ordered = Vec::with_capacity(self.shutdown.len());

        for phase in &self.shutdown {
            Self::push_shutdown_component_order(
                phase.component_name,
                &phase_indices_by_component,
                &descriptor_by_name,
                &mut visiting,
                &mut visited,
                &mut ordered,
            );
        }

        ordered
    }

    fn push_shutdown_component_order(
        component_name: &'static str,
        phase_indices_by_component: &HashMap<&'static str, Vec<usize>>,
        descriptor_by_name: &HashMap<&'static str, &RuntimeComponentDescriptor>,
        visiting: &mut HashSet<&'static str>,
        visited: &mut HashSet<&'static str>,
        ordered: &mut Vec<usize>,
    ) {
        if visited.contains(component_name) {
            return;
        }
        if !visiting.insert(component_name) {
            aster_forge_logging::warn!(
                component = component_name,
                "runtime component dependency cycle detected during shutdown ordering"
            );
            return;
        }

        if let Some(descriptor) = descriptor_by_name.get(component_name) {
            for dependency in &descriptor.dependencies {
                if phase_indices_by_component.contains_key(dependency) {
                    Self::push_shutdown_component_order(
                        dependency,
                        phase_indices_by_component,
                        descriptor_by_name,
                        visiting,
                        visited,
                        ordered,
                    );
                }
            }
        }

        visiting.remove(component_name);
        visited.insert(component_name);
        // Dependencies are per-component, so the DFS stays per-component; when a
        // component is emitted, every phase it registered runs in registration order.
        if let Some(indices) = phase_indices_by_component.get(component_name) {
            ordered.extend(indices);
        }
    }

    /// Returns how many components are registered.
    #[must_use]
    pub fn len(&self) -> usize {
        self.components.len()
    }

    /// Returns whether no components are registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.components.is_empty()
    }
}

/// Builder for one runtime component registration.
pub struct RuntimeComponentBuilder<'a> {
    registry: &'a mut RuntimeComponentRegistry,
    index: usize,
}

impl RuntimeComponentBuilder<'_> {
    /// Sets the component category.
    pub fn kind(&mut self, kind: RuntimeComponentKind) -> &mut Self {
        self.descriptor_mut().kind = kind;
        self
    }

    /// Adds one component dependency.
    pub fn depends_on(&mut self, dependency: &'static str) -> &mut Self {
        let descriptor = self.descriptor_mut();
        if !descriptor.dependencies.contains(&dependency) {
            descriptor.dependencies.push(dependency);
        }
        self
    }

    /// Adds component dependencies in order.
    pub fn depends_on_all(&mut self, dependencies: &[&'static str]) -> &mut Self {
        for dependency in dependencies {
            self.depends_on(dependency);
        }
        self
    }

    /// Registers a component startup phase owned by this component.
    pub fn startup<F, Fut>(
        &mut self,
        phase_name: &'static str,
        failure_policy: StartupPhaseFailurePolicy,
        phase: F,
    ) -> &mut Self
    where
        F: FnMut() -> Fut + Send + 'static,
        Fut: Future<Output = Result<(), PhaseError>> + Send + 'static,
    {
        let component = self.descriptor_mut().name;
        self.registry
            .startup
            .phase(component, phase_name, failure_policy, phase);
        self.descriptor_mut()
            .startup
            .push(RuntimeStartupDescriptor {
                phase_name,
                failure_policy,
            });
        self
    }

    /// Registers a component health check: `options` say whether it is required, its timeout and
    /// the scopes that run it.
    pub fn health<F, Fut>(
        &mut self,
        check_name: &'static str,
        options: HealthCheckOptions,
        check: F,
    ) -> &mut Self
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = HealthComponentReport> + Send + 'static,
    {
        self.registry.health.register(check_name, options, check);
        self.descriptor_mut()
            .health_checks
            .push(HealthCheckDescriptor {
                name: check_name,
                requirement: options.requirement,
                timeout: options.timeout,
                scopes: options.scopes,
            });
        self
    }

    /// Registers a component shutdown phase.
    ///
    /// A component may register multiple shutdown phases; they run in registration
    /// order, after the shutdown phases of the component's dependencies. Registering
    /// the same phase name twice for one component is almost always a duplicated
    /// registration accident, so the second registration is refused:
    /// [`RuntimeComponentRegistry::validate`] (and so `AsterRuntimeBuilder::build`) returns
    /// [`RuntimeComponentGraphError::DuplicateShutdownPhase`] and the runtime does not start.
    pub fn shutdown<F, Fut>(
        &mut self,
        phase_name: &'static str,
        timeout: Option<Duration>,
        mut phase: F,
    ) -> &mut Self
    where
        F: FnMut() -> Fut + Send + 'static,
        Fut: Future<Output = Result<(), PhaseError>> + Send + 'static,
    {
        let component_name = self.descriptor_mut().name;
        if self.registry.shutdown.iter().any(|registered| {
            registered.component_name == component_name && registered.phase_name == phase_name
        }) {
            self.registry.registration_error.get_or_insert(
                RuntimeComponentGraphError::DuplicateShutdownPhase {
                    component: component_name,
                    phase: phase_name,
                },
            );
            return self;
        }
        self.registry.shutdown.push(RuntimeComponentShutdownPhase {
            component_name,
            phase_name,
            timeout,
            phase: Box::new(move || Box::pin(phase())),
        });
        self.descriptor_mut()
            .shutdown
            .push(RuntimeShutdownDescriptor {
                phase_name,
                timeout,
            });
        self
    }

    /// Registers a shutdown phase that consumes one owned value at most once.
    ///
    /// This is the common shape for database handles, background task sets,
    /// and other shutdown-only resources. Re-running the registry after the
    /// value has already been consumed becomes a no-op success.
    pub fn shutdown_once<T, F, Fut>(
        &mut self,
        phase_name: &'static str,
        timeout: Option<Duration>,
        value: T,
        phase: F,
    ) -> &mut Self
    where
        T: Send + 'static,
        F: FnOnce(T) -> Fut + Send + 'static,
        Fut: Future<Output = Result<(), PhaseError>> + Send + 'static,
    {
        let mut value = Some(value);
        let mut phase = Some(phase);
        self.shutdown(phase_name, timeout, move || {
            let value = value.take();
            let phase = phase.take();
            async move {
                if let (Some(value), Some(phase)) = (value, phase) {
                    phase(value).await?;
                }
                Ok(())
            }
        })
    }

    #[expect(
        clippy::indexing_slicing,
        reason = "the index is the position `component` found or pushed, and the registry never removes a component"
    )]
    fn descriptor_mut(&mut self) -> &mut RuntimeComponentDescriptor {
        &mut self.registry.components[self.index]
    }
}

#[cfg(test)]
mod tests;
