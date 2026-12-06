//! Service lifecycle runner.
//!
//! This module contains the shared entrypoint mechanics for Aster services.
//! Product crates still build their HTTP server, application state, background
//! workers, and business hooks, while Forge owns the repeated runtime flow:
//! register components, run startup phases, wait for termination, stop the main
//! service, run product before-shutdown hooks, run component shutdown phases,
//! and return the service output.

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
struct RuntimeSignalTask(JoinHandle<()>);

impl Drop for RuntimeSignalTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl RuntimeSignalTask {
    async fn cancel_and_join(mut self) {
        // Once the service has stopped, its signal callback has no remaining stop work to own.
        // Join cancellation before component cleanup can release the callback's dependencies.
        self.0.abort();
        if let Err(error) = (&mut self.0).await
            && error.is_panic()
        {
            aster_forge_logging::error!(
                error = &error as &dyn std::error::Error,
                "runtime signal callback panicked"
            );
        }
    }
}

/// Runs one service future with shared Aster shutdown mechanics.
///
/// This lower-level helper exists for tests and uncommon one-off runners. New
/// product entrypoints should prefer [`AsterRuntime::builder`] and register the
/// main service through [`RuntimeServiceComponent`].
pub struct ServiceLifecycle<S> {
    server: S,
    shutdown_token: CancellationToken,
}

impl<S> ServiceLifecycle<S> {
    /// Creates a lifecycle runner for `server` and `shutdown_token`.
    pub fn new(server: S, shutdown_token: CancellationToken) -> Self {
        Self {
            server,
            shutdown_token,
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

/// Wrapper for components that only register runtime descriptors and hooks.
pub struct RuntimeComponentBundleRegistration<B> {
    bundle: B,
}

/// Component factory that receives the runtime's shared shutdown token.
pub struct RuntimeComponentWithShutdown<C, F> {
    build: F,
    _component: PhantomData<fn() -> C>,
}

/// Fallible component factory that receives the runtime's shared shutdown token.
pub struct TryRuntimeComponentWithShutdown<C, F, E> {
    build: F,
    _component: PhantomData<fn() -> C>,
    _error: PhantomData<fn() -> E>,
}

/// Adapts a [`RuntimeComponentBundle`] for [`AsterRuntimeBuilder::component`].
pub const fn runtime_component<B>(bundle: B) -> RuntimeComponentBundleRegistration<B> {
    RuntimeComponentBundleRegistration { bundle }
}

/// Builds one runtime component from the runtime's shared shutdown token.
///
/// Use this when a product component needs the same token that `AsterRuntime`
/// cancels on termination signals, for example an HTTP server, config reload
/// subscription, or background worker group.
pub fn runtime_component_with_shutdown<C, F>(build: F) -> RuntimeComponentWithShutdown<C, F>
where
    F: FnOnce(CancellationToken) -> C,
{
    RuntimeComponentWithShutdown {
        build,
        _component: PhantomData,
    }
}

/// Fallible variant of [`runtime_component_with_shutdown`].
pub fn try_runtime_component_with_shutdown<C, F, E>(
    build: F,
) -> TryRuntimeComponentWithShutdown<C, F, E>
where
    F: FnOnce(CancellationToken) -> Result<C, E>,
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
    /// Creates a shutdown-only resource component.
    pub fn new<F, Fut>(
        component_name: &'static str,
        kind: RuntimeComponentKind,
        phase_name: &'static str,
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
            dependencies: &[],
            resource,
            shutdown: Box::new(move |resource| Box::pin(shutdown(resource))),
        }
    }

    /// Declares components that must shut down before this resource.
    #[must_use]
    pub const fn depends_on_all(mut self, dependencies: &'static [&'static str]) -> Self {
        self.dependencies = dependencies;
        self
    }
}

impl<T> RuntimeComponentBundle for ShutdownResourceComponent<T>
where
    T: Send + 'static,
{
    fn register(self, registry: &mut RuntimeComponentRegistry) {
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

/// Creates a shutdown-only resource component registration.
pub fn shutdown_resource_component<T, F, Fut>(
    component_name: &'static str,
    kind: RuntimeComponentKind,
    phase_name: &'static str,
    resource: T,
    shutdown: F,
) -> RuntimeComponentBundleRegistration<ShutdownResourceComponent<T>>
where
    T: Send + 'static,
    F: FnOnce(T) -> Fut + Send + 'static,
    Fut: Future<Output = Result<(), PhaseError>> + Send + 'static,
{
    runtime_component(ShutdownResourceComponent::new(
        component_name,
        kind,
        phase_name,
        resource,
        shutdown,
    ))
}

/// Creates a shutdown-only resource component registration with dependencies.
pub fn shutdown_resource_component_after<T, F, Fut>(
    component_name: &'static str,
    kind: RuntimeComponentKind,
    phase_name: &'static str,
    dependencies: &'static [&'static str],
    resource: T,
    shutdown: F,
) -> RuntimeComponentBundleRegistration<ShutdownResourceComponent<T>>
where
    T: Send + 'static,
    F: FnOnce(T) -> Fut + Send + 'static,
    Fut: Future<Output = Result<(), PhaseError>> + Send + 'static,
{
    runtime_component(
        ShutdownResourceComponent::new(component_name, kind, phase_name, resource, shutdown)
            .depends_on_all(dependencies),
    )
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

impl<S, B> AsterRuntimeComponent<S> for RuntimeComponentBundleRegistration<B>
where
    B: RuntimeComponentBundle + Send + 'static,
{
    type Output = AsterRuntimeBuilder<S>;

    fn apply(self, mut builder: AsterRuntimeBuilder<S>) -> Self::Output {
        builder
            .components
            .push(Box::new(move |registry| self.bundle.register(registry)));
        builder
    }
}

impl<S, C, F> AsterRuntimeComponent<S> for RuntimeComponentWithShutdown<C, F>
where
    C: AsterRuntimeComponent<S>,
    F: FnOnce(CancellationToken) -> C,
{
    type Output = C::Output;

    fn apply(self, builder: AsterRuntimeBuilder<S>) -> Self::Output {
        let component = (self.build)(builder.shutdown_token.clone());
        component.apply(builder)
    }
}

impl<S, C, F, E> AsterRuntimeComponent<S> for TryRuntimeComponentWithShutdown<C, F, E>
where
    C: AsterRuntimeComponent<S>,
    F: FnOnce(CancellationToken) -> Result<C, E>,
{
    type Output = Result<C::Output, E>;

    fn apply(self, builder: AsterRuntimeBuilder<S>) -> Self::Output {
        let component = (self.build)(builder.shutdown_token.clone())?;
        Ok(component.apply(builder))
    }
}

impl<B> RuntimeComponentBundle for RuntimeComponentBundleRegistration<B>
where
    B: RuntimeComponentBundle,
{
    fn register(self, registry: &mut RuntimeComponentRegistry) {
        self.bundle.register(registry);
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
            } => Some(source.as_ref()),
            Self::MissingService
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
pub struct AsterRuntime<S> {
    service: S,
    shutdown_token: CancellationToken,
    service_shutdown_token: CancellationToken,
    stop_on_signal: RuntimeHook,
    before_shutdown: RuntimeHook,
    registry: RuntimeComponentRegistry,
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
    /// When a required startup phase aborts, component shutdown phases still run
    /// best-effort before the startup error is returned, so components that already
    /// completed startup (connection pools, spawned workers, buffered writers) get
    /// a chance to release their resources.
    ///
    /// # Errors
    ///
    /// Returns a startup report error when a required startup phase aborts, or a shutdown
    /// report error after all cleanup phases run if any phase fails or times out. A panicking
    /// before-shutdown hook also returns an error after component cleanup. Best-effort product
    /// hooks should handle their own errors and return success explicitly.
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
        let startup_report = self.registry.startup().await;
        if let Some((phase, source)) = startup_report.abort_cause() {
            let source = Arc::clone(source);
            self.shutdown_token.cancel();
            self.service_shutdown_token.cancel();
            let shutdown_report = self.registry.shutdown().await;
            log_shutdown_report(&shutdown_report);
            return Err(AsterRuntimeError::Startup {
                phase,
                source,
                report: startup_report,
                shutdown_report,
            });
        }

        let signal_task = RuntimeSignalTask(spawn_termination_signal_handler(
            self.shutdown_token.clone(),
            self.stop_on_signal,
        ));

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

        let mut registry = RuntimeComponentRegistry::new();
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

impl<S> ServiceLifecycle<S>
where
    S: Future,
{
    /// Runs the service future and product cleanup hooks.
    /// Cancels and joins its signal listener before invoking `after_stop`; dropping this run
    /// future also aborts the listener so it cannot retain resources of an abandoned service.
    /// Cancellation is signalled before cleanup, including service panic and run cancellation.
    ///
    /// # Panics
    /// Service panics are resumed with their original payload after `after_stop`. If only cleanup
    /// panics, its panic is resumed; if both panic, the original service panic takes precedence.
    /// Destruction of the completed service future is part of this boundary.
    pub async fn run<Stop, StopFut, AfterStop, AfterStopFut>(
        self,
        stop_on_signal: Stop,
        after_stop: AfterStop,
    ) -> S::Output
    where
        Stop: FnOnce() -> StopFut + Send + 'static,
        StopFut: Future<Output = ()> + Send + 'static,
        AfterStop: FnOnce() -> AfterStopFut,
        AfterStopFut: Future<Output = ()>,
    {
        let _shutdown_guard = self.shutdown_token.clone().drop_guard();
        let signal_task = RuntimeSignalTask(spawn_termination_signal_handler(
            self.shutdown_token.clone(),
            stop_on_signal,
        ));

        #[expect(
            clippy::redundant_async_block,
            reason = "the owning async block drops the completed service future inside catch_unwind"
        )]
        let server_result = AssertUnwindSafe(async { self.server.await })
            .catch_unwind()
            .await;
        self.shutdown_token.cancel();
        signal_task.cancel_and_join().await;
        aster_forge_logging::info!("server stopped");
        // Catch construction as well as polling, and retain the primary panic on double failure.
        let cleanup_result = AssertUnwindSafe(async { after_stop().await })
            .catch_unwind()
            .await;
        match (server_result, cleanup_result) {
            (Ok(output), Ok(())) => output,
            (Err(payload), cleanup) => {
                if cleanup.is_err() {
                    aster_forge_logging::error!("service cleanup also panicked");
                }
                std::panic::resume_unwind(payload)
            }
            (Ok(_), Err(payload)) => std::panic::resume_unwind(payload),
        }
    }
}

#[cfg(test)]
mod tests;
