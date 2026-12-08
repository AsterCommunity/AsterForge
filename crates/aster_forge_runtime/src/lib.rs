//! Shared runtime primitives for Aster services.
//!
//! This crate contains small process/runtime building blocks that are not tied
//! to a concrete product domain: health report aggregation, startup phase
//! coordination, shutdown phase coordination, buffered side-effect writing, and
//! termination signal handling, and runtime-lease supervision. Product crates still
//! own runtime state, audit events, background task shutdown order, database
//! handles, and service-specific readiness checks.
//!
//! Features:
//!
//! - `store`: the `aster_forge_runtime_leases` table, owned by this crate (RFC 0001):
//!   `RuntimeLeaseDbStore`, a `ForgeStore` built from a `ForgeReady` and the database
//!   implementation of [`RuntimeLeaseStore`], with its fence check
//!   (`RuntimeLeaseDbStore::check_fence_in`) and `current_holder`.
//!   Runtime-only consumers enable this alone.
//! - `migrations` (implies `store`): the domain's Forge migration set `migrations()` and
//!   the legacy-table import (`legacy`), for the component that runs the migrations.
//! - `test-support` (implies `store`; `[dev-dependencies]` only): `RuntimeLeaseDbStore::find`,
//!   a lease row as stored, for product tests.
//! - `db`: the `database` runtime component and health check over `aster_forge_db`
//!   handles.
//!
//! None of them selects a database TLS backend: the product selects it once on
//! `aster_forge_db`.
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::unreachable,
        clippy::expect_used,
        clippy::panic,
        clippy::unimplemented,
        clippy::todo
    )
)]

pub mod buffered;
pub mod component;
#[cfg(feature = "db")]
mod database;
pub mod health;
pub mod lease;
pub mod lifecycle;
#[cfg(feature = "migrations")]
mod migrations;
pub mod phase;
pub mod shutdown;
pub mod startup;
#[cfg(feature = "store")]
mod store;

pub use buffered::{
    BufferFlushError, BufferStopReport, BufferedBatchConfig, BufferedWriterEvent,
    BufferedWriterRetry, BufferedWriterSnapshot, BufferedWriterState, DIRECT_WAIT,
    ManagedBatchWriter, OverflowPolicy, RecordAdmission, RecordError, RecordRefusals, SinkReplay,
    WriteFailure, WriteFailureCause, WriteFailureClass,
};
pub use component::{
    RuntimeComponentBuilder, RuntimeComponentBundle, RuntimeComponentDescriptor,
    RuntimeComponentGraphError, RuntimeComponentKind, RuntimeComponentRegistry,
    RuntimeShutdownDescriptor, RuntimeStartupDescriptor, RuntimeTaskDescriptor,
};
#[cfg(feature = "db")]
pub use database::{
    DATABASE_COMPONENT, DATABASE_CONNECTIONS_SHUTDOWN_PHASE, DATABASE_HEALTH_CHECK,
    DATABASE_HEALTH_CHECK_TIMEOUT, DatabaseHealthComponent, DatabaseRuntimeComponent,
    check_database_component, database_component, database_component_after,
    database_health_component, database_health_options,
};
pub use health::{
    HealthCheckDescriptor, HealthCheckOptions, HealthCheckRegistry, HealthCheckRegistryBuilder,
    HealthCheckRequirement, HealthCheckScope, HealthCheckScopes, HealthComponentDetail,
    HealthComponentDetailValue, HealthComponentReport, HealthMetricsRecorder, HealthStatus,
    SystemHealthReport,
};
pub use lease::{
    DEFAULT_RUNTIME_LEASE_RETRY_INTERVAL, DEFAULT_RUNTIME_LEASE_TTL, RuntimeLeaseAcquire,
    RuntimeLeaseClaim, RuntimeLeaseConfig, RuntimeLeaseFence, RuntimeLeaseOwner, RuntimeLeaseStore,
    run_runtime_lease_supervisor, runtime_lease_expires_at,
};
pub use lifecycle::{
    AsterRuntime, AsterRuntimeBuilder, AsterRuntimeComponent, AsterRuntimeError,
    RuntimeComponentBundleRegistration, RuntimeComponentWithShutdown, RuntimeServiceComponent,
    ServiceLifecycle, ShutdownResourceComponent, TryRuntimeComponentWithShutdown,
    runtime_component, runtime_component_with_shutdown, shutdown_resource_component,
    shutdown_resource_component_after, try_runtime_component_with_shutdown,
};
#[cfg(feature = "migrations")]
pub use migrations::{legacy, migrations};
pub use phase::{PhaseError, PhasePanicked};
pub use shutdown::{
    RuntimeSignalError, ShutdownCoordinator, ShutdownPhaseReport, ShutdownPhaseStatus,
    ShutdownReport, TerminationSignal, log_shutdown_report, spawn_termination_signal_handler,
    wait_for_termination_signal,
};
pub use startup::{
    RuntimeTempDirError, RuntimeTempScopeProblem, StartupCoordinator, StartupPhaseFailurePolicy,
    StartupPhaseOutcome, StartupPhaseReport, StartupPhaseStatus, StartupReport,
    create_runtime_temp_dir_guard, ensure_runtime_temp_dir, run_optional_startup_phase,
    run_required_startup_phase,
};
#[cfg(feature = "test-support")]
pub use store::RuntimeLeaseSnapshot;
#[cfg(feature = "store")]
pub use store::{DOMAIN, RuntimeLeaseDbStore, RuntimeLeaseFenceError, RuntimeLeaseStoreError};
