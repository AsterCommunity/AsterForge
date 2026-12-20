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
//!   `RuntimeLeaseDbStore`, a `ForgeStore` built from a `ForgeReady`, with acquisition,
//!   renewal, release, its fence check (`RuntimeLeaseDbStore::check_fence_in`) and
//!   `current_holder`, and `run_runtime_lease_supervisor` over it.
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

mod buffered;
mod component;
#[cfg(feature = "db")]
mod database;
mod health;
mod lease;
mod lifecycle;
mod phase;
mod shutdown;
mod startup;

pub use buffered::{
    BufferFlushError, BufferStopReport, BufferedBatchConfig, BufferedWriterEvent,
    BufferedWriterRetry, BufferedWriterSnapshot, BufferedWriterState, CommitRisk, DIRECT_WAIT,
    DrainDeadline, ManagedBatchWriter, OverflowPolicy, RecordAdmission, RecordError,
    RecordRefusals, SinkReplay, WriteFailure, WriteFailureCause, WriteFailureClass,
};
pub use component::{
    Registration, RuntimeComponentBuilder, RuntimeComponentBundle, RuntimeComponentDescriptor,
    RuntimeComponentGraphError, RuntimeComponentKind, RuntimeComponentRegistry,
    RuntimeShutdownDescriptor, RuntimeStartupDescriptor,
};
#[cfg(feature = "db")]
pub use database::{
    DATABASE_COMPONENT, DATABASE_CONNECTIONS_SHUTDOWN_PHASE, DATABASE_HEALTH_CHECK,
    DATABASE_HEALTH_CHECK_TIMEOUT, DatabaseHealthComponent, DatabaseRuntimeComponent,
    check_database_component, database_health_options,
};
pub(crate) use health::HealthCheckRegistry;
pub use health::{
    HealthCheckDescriptor, HealthCheckOptions, HealthCheckRequirement, HealthCheckScope,
    HealthCheckScopes, HealthComponentDetail, HealthComponentDetailValue, HealthComponentReport,
    HealthMetricsRecorder, HealthStatus, SystemHealthReport,
};
#[cfg(feature = "migrations")]
pub use lease::migrations::{legacy, migrations};
#[cfg(feature = "test-support")]
pub use lease::store::RuntimeLeaseSnapshot;
#[cfg(feature = "store")]
pub use lease::store::{
    DOMAIN, RuntimeLeaseDbStore, RuntimeLeaseFenceError, RuntimeLeaseStoreError,
};
#[cfg(feature = "store")]
pub use lease::supervisor::run_runtime_lease_supervisor;
pub use lease::supervisor::{
    DEFAULT_RUNTIME_LEASE_RETRY_INTERVAL, DEFAULT_RUNTIME_LEASE_TTL, FencedWrite,
    RuntimeLeaseAcquire, RuntimeLeaseClaim, RuntimeLeaseConfig, RuntimeLeaseFence,
    RuntimeLeaseHealth, RuntimeLeaseOwner, runtime_lease_expires_at,
};
pub use lifecycle::{
    AsterRuntime, AsterRuntimeBuilder, AsterRuntimeComponent, AsterRuntimeError,
    RuntimeServiceComponent, ShutdownResourceComponent, TryRuntimeComponentWithShutdown,
    try_runtime_component_with_shutdown,
};
pub use phase::{PhaseError, PhasePanicked};
pub(crate) use shutdown::{
    InstallTerminationSignals, SignalListeners, install_termination_signal_listeners,
    log_shutdown_report, spawn_termination_signal_handler,
};
pub use shutdown::{ShutdownPhaseReport, ShutdownPhaseStatus, ShutdownReport};
pub(crate) use startup::StartupCoordinator;
pub use startup::{
    RuntimeTempDirError, RuntimeTempScopeProblem, StartupPhaseFailurePolicy, StartupPhaseReport,
    StartupPhaseStatus, StartupReport, create_runtime_temp_dir_guard, ensure_runtime_temp_dir,
};
