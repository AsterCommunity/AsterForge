//! Service lifecycle runner.

use std::error::Error;
use std::fmt;
use std::future::Future;
use std::marker::PhantomData;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::Arc;

use futures::FutureExt;
use tokio::task::JoinHandle;

use tokio_util::sync::CancellationToken;

use crate::{
    PhaseError, RuntimeComponentBundle, RuntimeComponentKind, RuntimeComponentRegistry,
    log_shutdown_report, spawn_termination_signal_handler,
};

type RuntimeHookFuture = Pin<Box<dyn Future<Output = ()> + Send>>;
type RuntimeHook = Box<dyn FnOnce() -> RuntimeHookFuture + Send>;
type RuntimeComponentRegistration = Box<dyn FnOnce(&mut RuntimeComponentRegistry) + Send>;
type ShutdownResourceFuture = Pin<Box<dyn Future<Output = Result<(), PhaseError>> + Send>>;
type ShutdownResourceFn<T> = Box<dyn FnOnce(T) -> ShutdownResourceFuture + Send>;

fn empty_runtime_hook() -> RuntimeHook {
    Box::new(|| Box::pin(async {}))
}

/// Keeps the internal signal listener owned by its service run, including cancellation paths.
struct RuntimeSignalTask {
    task: JoinHandle<()>,
    gate: Arc<crate::takeover::TakeoverGate>,
}

impl Drop for RuntimeSignalTask {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl RuntimeSignalTask {
    fn new(task: JoinHandle<()>, gate: Arc<crate::takeover::TakeoverGate>) -> Self {
        Self { task, gate }
    }

    async fn cancel_and_join(mut self) {
        // One atomic claim decides whether this runtime may abort the idle handler: a signal
        // that claimed the handler first owns the takeover decision and the product stop
        // hook, so aborting here could cut that hook short. Without a signal the handler only
        // waits on the listener and is aborted; either way it is joined before component
        // cleanup can release the callback's dependencies.
        if self.gate.claim_abort() {
            self.task.abort();
        }
        if let Err(error) = (&mut self.task).await
            && error.is_panic()
        {
            aster_forge_logging::error!(
                error = &error as &dyn std::error::Error,
                "runtime signal callback panicked"
            );
        }
    }
}

/// Component that provides the main runtime service future.
///
/// Exactly one runtime service component must be registered. HTTP products
/// usually expose a small `http_component(...)` constructor that builds this
/// value from an Actix `Server`, its `ServerHandle`, and the shared shutdown
/// token.
pub struct RuntimeServiceComponent<S> {
    component_name: &'static str,
    kind: RuntimeComponentKind,
    service: S,
    shutdown_token: CancellationToken,
    stop_on_signal: RuntimeHook,
}

impl<S> RuntimeServiceComponent<S> {
    /// Creates a service component with a product-provided stop hook.
    /// The hook only stops the service; the runtime cancels it after the service future completes.
    /// Put resource cleanup in component shutdown phases so it runs after listener join.
    pub fn new<F, Fut>(
        component_name: &'static str,
        kind: RuntimeComponentKind,
        service: S,
        shutdown_token: CancellationToken,
        stop_on_signal: F,
    ) -> Self
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        Self {
            component_name,
            kind,
            service,
            shutdown_token,
            stop_on_signal: Box::new(move || Box::pin(stop_on_signal())),
        }
    }

    fn into_parts(self) -> RuntimeServiceParts<S> {
        RuntimeServiceParts {
            service: self.service,
            shutdown_token: self.shutdown_token,
            stop_on_signal: self.stop_on_signal,
        }
    }
}

struct RuntimeServiceParts<S> {
    service: S,
    shutdown_token: CancellationToken,
    stop_on_signal: RuntimeHook,
}

/// Runtime component adapter used by [`AsterRuntimeBuilder::component`].
///
/// Service components can change the builder's service future type. Registry
/// components keep the current builder type and only add lifecycle descriptors
/// and hooks.
pub trait AsterRuntimeComponent<S> {
    /// Builder type returned after this component is applied.
    type Output;

    /// Applies the component to the runtime builder.
    fn apply(self, builder: AsterRuntimeBuilder<S>) -> Self::Output;
}

/// A fallible service factory that receives the runtime's shared shutdown token: made by
/// [`try_runtime_component_with_shutdown`].
pub struct TryRuntimeComponentWithShutdown<C, F, E> {
    build: F,
    _component: PhantomData<fn() -> C>,
    _error: PhantomData<fn() -> E>,
}

/// Builds the runtime's service ([`RuntimeServiceComponent`]) from the runtime's shared shutdown
/// token, when building it can fail (binding an HTTP listener): the builder's `.component(..)`
/// then returns the error. Only a service: every other component takes the token from
/// [`RuntimeComponentRegistry::shutdown_token`] when it registers (#608).
pub fn try_runtime_component_with_shutdown<Service, F, E>(
    build: F,
) -> TryRuntimeComponentWithShutdown<RuntimeServiceComponent<Service>, F, E>
where
    F: FnOnce(CancellationToken) -> Result<RuntimeServiceComponent<Service>, E>,
{
    TryRuntimeComponentWithShutdown {
        build,
        _component: PhantomData,
        _error: PhantomData,
    }
}

/// Runtime component for one shutdown-only owned resource.
///
/// This adapter is useful for product-owned resources whose lifecycle is
/// otherwise simple: declare a component, optional dependencies, and a shutdown
/// phase that consumes the resource exactly once. Product crates still own the
/// resource type and the shutdown closure; Forge owns the component boilerplate.
pub struct ShutdownResourceComponent<T> {
    component_name: &'static str,
    kind: RuntimeComponentKind,
    phase_name: &'static str,
    dependencies: &'static [&'static str],
    resource: T,
    shutdown: ShutdownResourceFn<T>,
}

impl<T> ShutdownResourceComponent<T> {
    /// A shutdown-only resource component: `shutdown` consumes `resource` once, in the phase
    /// `phase_name`, after every component in `after` has shut down. The list is always explicit
    /// (`&[]` for none): which components may still use the resource is the point of the
    /// component.
    pub fn new<F, Fut>(
        component_name: &'static str,
        kind: RuntimeComponentKind,
        phase_name: &'static str,
        after: &'static [&'static str],
        resource: T,
        shutdown: F,
    ) -> Self
    where
        F: FnOnce(T) -> Fut + Send + 'static,
        Fut: Future<Output = Result<(), PhaseError>> + Send + 'static,
    {
        Self {
            component_name,
            kind,
            phase_name,
            dependencies: after,
            resource,
            shutdown: Box::new(move |resource| Box::pin(shutdown(resource))),
        }
    }
}

impl<T> RuntimeComponentBundle for ShutdownResourceComponent<T>
where
    T: Send + 'static,
{
    fn register(self, registry: &mut RuntimeComponentRegistry, _: crate::Registration) {
        let Self {
            component_name,
            kind,
            phase_name,
            dependencies,
            resource,
            shutdown,
        } = self;
        registry
            .component(component_name)
            .kind(kind)
            .depends_on_all(dependencies)
            .shutdown_once(phase_name, None, resource, shutdown);
    }
}

impl<S, Service> AsterRuntimeComponent<S> for RuntimeServiceComponent<Service> {
    type Output = AsterRuntimeBuilder<Service>;

    fn apply(self, mut builder: AsterRuntimeBuilder<S>) -> Self::Output {
        let component_name = self.component_name;
        let kind = self.kind;
        let assembly_error = if builder.service.is_some() {
            Some(AsterRuntimeError::DuplicateService)
        } else {
            builder.assembly_error
        };
        builder.components.push(Box::new(move |registry| {
            registry.component(component_name).kind(kind);
        }));

        AsterRuntimeBuilder {
            service: Some(self.into_parts()),
            shutdown_token: builder.shutdown_token,
            before_shutdown: builder.before_shutdown,
            components: builder.components,
            assembly_error,
        }
    }
}

/// Every [`RuntimeComponentBundle`] is a runtime component: Forge's component types and closures
/// `|registry: &mut RuntimeComponentRegistry| { .. }` alike. It is registered when the runtime is
/// built, into a registry whose [`shutdown_token`](RuntimeComponentRegistry::shutdown_token) is
/// the runtime's.
impl<S, B> AsterRuntimeComponent<S> for B
where
    B: RuntimeComponentBundle + Send + 'static,
{
    type Output = AsterRuntimeBuilder<S>;

    fn apply(self, mut builder: AsterRuntimeBuilder<S>) -> Self::Output {
        builder.components.push(Box::new(move |registry| {
            registry.register_bundle(self);
        }));
        builder
    }
}

impl<S, Service, F, E> AsterRuntimeComponent<S>
    for TryRuntimeComponentWithShutdown<RuntimeServiceComponent<Service>, F, E>
where
    F: FnOnce(CancellationToken) -> Result<RuntimeServiceComponent<Service>, E>,
{
    type Output = Result<AsterRuntimeBuilder<Service>, E>;

    fn apply(self, builder: AsterRuntimeBuilder<S>) -> Self::Output {
        let component = (self.build)(builder.shutdown_token.clone())?;
        Ok(component.apply(builder))
    }
}

/// Error returned when runtime assembly or startup/shutdown lifecycle work fails.
///
/// `Display` is fixed text naming the failed phase; the phase's own error is the `source()`, with
/// its original type (reach it with `downcast_ref`). The reports keep every phase result.
#[derive(Debug, Clone)]
pub enum AsterRuntimeError {
    /// No service component was registered.
    MissingService,
    /// More than one service component was registered.
    DuplicateService,
    /// Runtime component dependencies cannot be resolved.
    ComponentGraph {
        /// Underlying component graph validation error.
        source: crate::RuntimeComponentGraphError,
    },
    /// A required startup phase aborted runtime startup.
    Startup {
        /// Name of the required startup phase that failed.
        phase: &'static str,
        /// Error returned by that phase, or [`crate::PhasePanicked`].
        source: Arc<dyn Error + Send + Sync>,
        /// Startup report that contains the failing phase.
        report: crate::StartupReport,
        /// Cleanup report, including any secondary drain or dependency-close failures.
        shutdown_report: crate::ShutdownReport,
    },
    /// The main service panicked. Product hooks and component cleanup still ran.
    Service {
        /// Cleanup report, including secondary drain or dependency-close failures.
        shutdown_report: crate::ShutdownReport,
        /// Whether the product before-shutdown hook also panicked.
        before_shutdown_panicked: bool,
    },
    /// The product before-shutdown hook panicked. Component cleanup still completed.
    BeforeShutdown {
        /// Cleanup report, including secondary drain or dependency-close failures.
        shutdown_report: crate::ShutdownReport,
    },
    /// One or more shutdown phases failed or timed out. All remaining phases still ran.
    Shutdown {
        /// Name of the first shutdown phase that failed or timed out.
        phase: &'static str,
        /// Error returned by that phase, or `None` when it timed out.
        source: Option<Arc<dyn Error + Send + Sync>>,
        /// Complete ordered report, including failures and dependency cleanup results.
        report: crate::ShutdownReport,
    },
    /// A termination signal cancelled startup. Components that started (components without
    /// startup phases, or with at least one startup phase that began executing) were cleaned up;
    /// components whose startup never began are not shut down and are absent from the shutdown
    /// report.
    StartupCancelled {
        /// Startup report: how far startup got before the signal arrived. It keeps the
        /// phases that completed before the cancellation; the interrupted phase and phases
        /// that never ran are absent.
        startup_report: crate::StartupReport,
        /// Cleanup report: shutdown phases of the components that started; components whose
        /// startup never began are skipped and absent.
        shutdown_report: crate::ShutdownReport,
    },
    /// The platform refused to install the termination signal listeners. The runtime stops
    /// before startup: a process that cannot observe termination signals would otherwise exit
    /// "gracefully" with status 0 the moment its orchestration asks it to stop.
    SignalInstall {
        /// The underlying install failure.
        source: Arc<dyn Error + Send + Sync>,
    },
}

// Written by hand rather than with thiserror: a `#[source]` field of type `Arc<dyn Error>` would
// return the `Arc` itself (it implements `Error`), which hides the phase error's type from
// `downcast_ref`. Returning the inner error keeps the original type reachable.
impl fmt::Display for AsterRuntimeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingService => f.write_str("runtime requires exactly one service component"),
            Self::DuplicateService => f.write_str("runtime only supports one service component"),
            Self::ComponentGraph { .. } => f.write_str("runtime component graph is invalid"),
            Self::Startup { phase, .. } => {
                write!(f, "runtime startup aborted by required phase {phase}")
            }
            Self::Service { .. } => f.write_str("runtime service panicked"),
            Self::BeforeShutdown { .. } => f.write_str("runtime before-shutdown hook panicked"),
            Self::Shutdown { phase, .. } => write!(
                f,
                "runtime shutdown completed with failed phases, first failed phase {phase}"
            ),
            Self::StartupCancelled { .. } => {
                f.write_str("runtime startup cancelled by a termination signal")
            }
            Self::SignalInstall { .. } => {
                f.write_str("runtime could not install the termination signal listeners")
            }
        }
    }
}

impl Error for AsterRuntimeError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::ComponentGraph { source } => Some(source),
            Self::Startup { source, .. }
            | Self::Shutdown {
                source: Some(source),
                ..
            }
            | Self::SignalInstall { source } => Some(source.as_ref()),
            Self::StartupCancelled { .. }
            | Self::MissingService
            | Self::DuplicateService
            | Self::Service { .. }
            | Self::BeforeShutdown { .. }
            | Self::Shutdown { source: None, .. } => None,
        }
    }
}

/// Product-facing runtime runner built from service and component registrations.
///
/// Product entrypoints should register the main service as a component, then
/// register database, task, mail, product, or shutdown bundles in the same
/// chain:
///
/// ```ignore
/// AsterRuntime::builder()
///     .component(http_component(...))
///     .component(database_component(...))
///     .component(task_component(...))
///     .run()
///     .await?;
/// ```
///
/// The runtime holds the shared entrypoint mechanics for Aster services.
/// Product crates still build their HTTP server, application state, background
/// workers, and business hooks, while Forge owns the repeated runtime flow:
/// register components, run startup phases, wait for termination, stop the main
/// service, run product before-shutdown hooks, run component shutdown phases,
/// and return the service output.
pub struct AsterRuntime<S> {
    service: S,
    shutdown_token: CancellationToken,
    service_shutdown_token: CancellationToken,
    stop_on_signal: RuntimeHook,
    before_shutdown: RuntimeHook,
    registry: RuntimeComponentRegistry,
    /// Installs the platform's termination signal listeners. Production builds the real
    /// installer; the parameter exists so tests can inject one that always fails.
    install_signals: crate::InstallTerminationSignals,
}

impl AsterRuntime<()> {
    /// Creates a runtime builder.
    #[must_use]
    pub fn builder() -> AsterRuntimeBuilder<()> {
        AsterRuntimeBuilder::new()
    }
}

impl<S> AsterRuntime<S>
where
    S: Future,
{
    /// Runs startup, the main service, before-shutdown hooks, and component shutdown.
    /// The owned signal listener is cancelled and joined after the service stops, before cleanup.
    ///
    /// When a required startup phase aborts, shutdown phases of the components that started
    /// still run best-effort before the startup error is returned, so started components
    /// (connection pools, spawned workers, buffered writers) get a chance to release their
    /// resources. Components whose startup phases never began are not shut down: a component
    /// without startup phases always shuts down, and one with startup phases shuts down once
    /// any of them began executing (including the phase that failed or was cancelled).
    ///
    /// # Errors
    ///
    /// Returns [`AsterRuntimeError::SignalInstall`] before startup when the platform refuses to
    /// install the termination signal listeners, a startup report error when a required startup
    /// phase aborts, or a shutdown report error after all cleanup phases run if any phase fails
    /// or times out. A panicking before-shutdown hook also returns an error after component
    /// cleanup. Best-effort product hooks should handle their own errors and return success
    /// explicitly.
    /// Service panics become [`AsterRuntimeError::Service`] after cleanup, preserving secondary
    /// hook and shutdown failures without exposing the panic payload. Ordinary service outputs
    /// (including product `Result::Err` values) are returned unchanged when cleanup succeeds.
    /// This also covers destruction of the service future after it finishes.
    ///
    /// The shared and service cancellation tokens are cancelled before cleanup on every exit.
    /// Dropping a polled run future also cancels these tokens, but cannot await cleanup; callers
    /// must let `run` complete to guarantee asynchronous drain and worker joins.
    pub async fn run(mut self) -> Result<S::Output, AsterRuntimeError> {
        let _shutdown_guard = self.shutdown_token.clone().drop_guard();
        let _service_shutdown_guard = self.service_shutdown_token.clone().drop_guard();
        // Install the signal listeners before anything starts: an environment that refuses
        // signal handlers fails the run here instead of exiting gracefully with status 0 the
        // first time its orchestration asks it to stop.
        let listeners =
            (self.install_signals)().map_err(|error| AsterRuntimeError::SignalInstall {
                source: Arc::new(error),
            })?;
        // The handler drives the shutdown token from the first moment, so a signal
        // interrupts a hung startup. The product stop hook only runs once startup
        // completed: a signal during startup cancels startup, and there is no service to
        // stop yet; a signal racing the takeover is decided by the gate (#912).
        let gate = Arc::new(crate::takeover::TakeoverGate::new());
        // Dropping a polled run future mid-startup never reaches a decision: the guard
        // abandons the gate so the signal handler does not wait for one.
        let _gate_guard = crate::takeover::TakeoverGuard::new(Arc::clone(&gate));
        let signal_task = RuntimeSignalTask::new(
            spawn_termination_signal_handler(
                listeners,
                self.shutdown_token.clone(),
                Arc::clone(&gate),
                self.stop_on_signal,
            ),
            Arc::clone(&gate),
        );

        let startup_report = self.registry.startup(&self.shutdown_token).await;
        if startup_report.was_cancelled() {
            gate.mark_no_service();
            self.shutdown_token.cancel();
            self.service_shutdown_token.cancel();
            let shutdown_report = self.registry.shutdown().await;
            log_shutdown_report(&shutdown_report);
            signal_task.cancel_and_join().await;
            aster_forge_logging::info!("startup cancelled by a termination signal");
            return Err(AsterRuntimeError::StartupCancelled {
                startup_report,
                shutdown_report,
            });
        }
        if let Some((phase, source)) = startup_report.abort_cause() {
            gate.mark_no_service();
            let source = Arc::clone(source);
            self.shutdown_token.cancel();
            self.service_shutdown_token.cancel();
            let shutdown_report = self.registry.shutdown().await;
            log_shutdown_report(&shutdown_report);
            signal_task.cancel_and_join().await;
            return Err(AsterRuntimeError::Startup {
                phase,
                source,
                report: startup_report,
                shutdown_report,
            });
        }
        gate.mark_taken_over();

        // Own the await inside the boundary so destruction of a completed service future is
        // covered as well as its poll. Destruction after catch_unwind would bypass cleanup.
        #[expect(
            clippy::redundant_async_block,
            reason = "the owning async block drops the completed service future inside catch_unwind"
        )]
        let output = AssertUnwindSafe(async { self.service.await })
            .catch_unwind()
            .await;
        // Workers may wait only for cancellation. Wake them before any hook tries to join them,
        // including when the service ends without a process signal or unwinds unexpectedly.
        self.shutdown_token.cancel();
        self.service_shutdown_token.cancel();
        signal_task.cancel_and_join().await;
        aster_forge_logging::info!("service stopped");

        // The product hook precedes audit drain. Isolate both construction and polling so a
        // panic cannot skip writer join or database close, and retain secondary cleanup errors.
        let before_shutdown_failed = AssertUnwindSafe(async { (self.before_shutdown)().await })
            .catch_unwind()
            .await
            .is_err();

        let report = self.registry.shutdown().await;
        log_shutdown_report(&report);
        let Ok(output) = output else {
            return Err(AsterRuntimeError::Service {
                shutdown_report: report,
                before_shutdown_panicked: before_shutdown_failed,
            });
        };
        if before_shutdown_failed {
            return Err(AsterRuntimeError::BeforeShutdown {
                shutdown_report: report,
            });
        }
        if let Some(failed) = report.first_failure() {
            let phase = failed.name;
            let source = match &failed.status {
                crate::ShutdownPhaseStatus::Failed(error) => Some(Arc::clone(error)),
                crate::ShutdownPhaseStatus::Succeeded | crate::ShutdownPhaseStatus::TimedOut => {
                    None
                }
            };
            return Err(AsterRuntimeError::Shutdown {
                phase,
                source,
                report,
            });
        }

        Ok(output)
    }
}

/// Builder for [`AsterRuntime`].
pub struct AsterRuntimeBuilder<S = ()> {
    service: Option<RuntimeServiceParts<S>>,
    shutdown_token: CancellationToken,
    before_shutdown: RuntimeHook,
    components: Vec<RuntimeComponentRegistration>,
    assembly_error: Option<AsterRuntimeError>,
}

impl AsterRuntimeBuilder<()> {
    fn new() -> Self {
        Self {
            service: None,
            shutdown_token: CancellationToken::new(),
            before_shutdown: empty_runtime_hook(),
            components: Vec::new(),
            assembly_error: None,
        }
    }
}

impl<S> AsterRuntimeBuilder<S> {
    /// Returns the runtime-owned shutdown token.
    ///
    /// This accessor is primarily for shared component crates that implement
    /// [`AsterRuntimeComponent`] and need to spawn work using the same token the runtime cancels
    /// on termination signals, service completion, startup abort, or cancellation of a polled run.
    pub fn shutdown_token(&self) -> &CancellationToken {
        &self.shutdown_token
    }

    /// Adds one runtime component.
    pub fn component<C>(self, component: C) -> C::Output
    where
        C: AsterRuntimeComponent<S>,
    {
        component.apply(self)
    }

    /// Registers a product hook that runs after the service future stops and before components.
    #[must_use]
    pub fn before_shutdown<F, Fut>(mut self, before_shutdown: F) -> Self
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        self.before_shutdown = Box::new(move || Box::pin(before_shutdown()));
        self
    }

    /// Builds the runtime runner.
    ///
    /// # Errors
    ///
    /// Returns an error when component assembly previously failed, no service was registered, or
    /// the component dependency graph is invalid.
    pub fn build(self) -> Result<AsterRuntime<S>, AsterRuntimeError> {
        if let Some(error) = self.assembly_error {
            return Err(error);
        }

        let Some(service) = self.service else {
            return Err(AsterRuntimeError::MissingService);
        };

        let mut registry =
            RuntimeComponentRegistry::with_shutdown_token(self.shutdown_token.clone());
        for component in self.components {
            component(&mut registry);
        }
        registry
            .validate()
            .map_err(|source| AsterRuntimeError::ComponentGraph { source })?;

        let service_shutdown_token = service.shutdown_token;
        let signal_shutdown = service_shutdown_token.clone();
        Ok(AsterRuntime {
            service: service.service,
            // Component factories receive this token even when the service was constructed
            // with a separate token. Keep both domains notified rather than replacing the root.
            shutdown_token: self.shutdown_token,
            service_shutdown_token,
            stop_on_signal: Box::new(move || {
                signal_shutdown.cancel();
                (service.stop_on_signal)()
            }),
            before_shutdown: self.before_shutdown,
            registry,
            install_signals: crate::install_termination_signal_listeners,
        })
    }
}

impl<S> AsterRuntimeBuilder<S>
where
    S: Future,
{
    /// Builds and runs the runtime.
    ///
    /// # Errors
    ///
    /// Returns assembly or startup/shutdown lifecycle errors.
    pub async fn run(self) -> Result<S::Output, AsterRuntimeError> {
        self.build()?.run().await
    }
}

#[cfg(test)]
mod tests;
