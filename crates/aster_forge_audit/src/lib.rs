//! Shared audit runtime integration and the audit log table for Aster services.
//!
//! Product crates own audit actions, detail schemas, authorization rules and operator-facing
//! presentation. Forge owns the runtime lifecycle contract shared by Aster products: record a
//! best-effort server start and shutdown audit event, then stop and join the caller-owned audit
//! writer before database handles close. Products pass the components the shutdown record waits
//! for (for example `aster_forge_mail::MAIL_OUTBOX_COMPONENT`) to every constructor explicitly.
//!
//! # Which entry point
//!
//! Audit has two write semantics, each with exactly one entry point (#272):
//!
//! | | Best-effort (the default) | Atomic (the exception) |
//! | --- | --- | --- |
//! | Entry | [`AuditWriter`]: a background queue, with a recovery file and replay for failed writes | [`AuditLogStore::create_in`] / [`AuditLogStore::create_many_in`] with the product's `&impl InTransaction` |
//! | Business transaction | None: the product records after its own commit | The same transaction |
//! | On audit failure | Logged and swallowed; failed writes are retained and replayed. The business is never rolled back | The error propagates and the business rolls back, by design: the operation must not count without its entry |
//! | Use for | Logins, downloads, ordinary operations: almost everything | Changes that must not happen without an entry: role or permission changes, storage policy promotion, forced purge |
//! | Accepted loss | An entry still queued when the process crashes after the business commit | None |
//!
//! "Audit must not roll back the business" is guaranteed by choosing the best-effort entry, not by
//! catching errors inside the business transaction: there is no third mode that writes on the
//! caller's connection and swallows the error. [`AuditLogStore::create_many`] replays the
//! writer's unconfirmed records.
//!
//! Features:
//!
//! - `store`: the `aster_forge_audit_logs` table, owned by this crate (RFC 0001):
//!   [`AuditLogStore`], a `ForgeStore` built from a `ForgeReady`, the buffered
//!   [`AuditWriter`] over it, and the streaming, formula-safe CSV export
//!   ([`AuditLogStore::export_csv`]). Runtime-only consumers enable this alone.
//! - `migrations` (implies `store`): the domain's Forge migration set `migrations()` and the
//!   legacy-table import (`legacy`), for the component that runs the migrations.
//!
//! Neither feature selects a database TLS backend: the product selects it once on
//! `aster_forge_db`.
//!
//! # CSV export
//!
//! Forge owns what two products would otherwise get subtly different: the rows (the filters of
//! [`AuditLogFilter`], a total [`AuditLogOrder`], a snapshot bound and keyset pages, see
//! [`AuditLogStore::export_csv`]), the cell encoding (RFC 4180 quoting and formula neutralization
//! through [`aster_forge_utils::csv`], applied to every text cell, product cells included), the
//! value format of the Forge-owned columns ([`AuditLogColumn`]) and the chunking. Products own
//! the HTTP route, permissions, the row limit, the file name, which columns to export and their
//! labels (i18n included), and every product column ([`AuditCsvProductColumns`]): actor names,
//! the details payload and its redaction.
//!
//! ## Streaming
//!
//! [`AuditCsvExport::next_chunk`] returns the header (after the byte order mark the layout
//! chose), then one chunk per page of at most [`AUDIT_CSV_BATCH_SIZE`] rows, then `None`. The
//! export holds one page at a time and only the last row between pages, so its memory does not
//! grow with the number of rows exported. It is a plain async pull, with no stream or HTTP type;
//! a product adapts it to its response body, for example with `futures::stream::try_unfold`.
//!
//! ## Redaction
//!
//! The Forge-owned columns are exported as stored, apart from formula neutralization: they hold
//! the metadata the product recorded, and an export of an audit log is meant to show it. The
//! idempotency key and the request digest are never exported. The details payload is not a
//! Forge column at all: its schema, and which of its keys are secret, belong to the product, so
//! a product that exports details supplies that column and redacts it there.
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

use std::future::Future;

#[cfg(feature = "store")]
mod csv_export;
#[cfg(feature = "store")]
mod db_writer;
#[cfg(feature = "migrations")]
mod migrations;
#[cfg(feature = "store")]
mod recovery;
#[cfg(feature = "store")]
mod store;

use aster_forge_runtime::{
    PhaseError, RuntimeComponentBundleRegistration, RuntimeComponentKind, RuntimeComponentRegistry,
    StartupPhaseFailurePolicy, runtime_component,
};

#[cfg(feature = "store")]
pub use csv_export::{
    AUDIT_CSV_BATCH_SIZE, AuditCsvColumn, AuditCsvExport, AuditCsvExportError, AuditCsvLayout,
    AuditCsvProductColumns, AuditLogColumn, NoProductColumns,
};
#[cfg(feature = "store")]
pub use db_writer::{
    AUDIT_WRITER_START_PHASE, AuditLogBufferConfig, AuditRecordError, AuditWriter,
    AuditWriterPhaseError, AuditWriterSnapshot, DEFAULT_AUDIT_LOG_BATCH_SIZE,
    DEFAULT_AUDIT_LOG_DELAYED_FLUSH_AFTER, DEFAULT_AUDIT_LOG_QUEUE_CAPACITY,
    audit_component_with_writer, audit_writer_component, finish_audit,
};
#[cfg(feature = "migrations")]
pub use migrations::{legacy, migrations};
#[cfg(feature = "store")]
pub use recovery::{AuditRecoveryError, preserve_unconfirmed, recovered};
#[cfg(feature = "store")]
pub use store::{
    AuditLogBatchError, AuditLogBatchOutcome, AuditLogCreate, AuditLogCreateOutcome,
    AuditLogCursor, AuditLogEntry, AuditLogField, AuditLogFieldProblem, AuditLogFilter,
    AuditLogOrder, AuditLogPage, AuditLogQuery, AuditLogQueryError, AuditLogSortKey,
    AuditLogSortValue, AuditLogStore, AuditLogStoreError, AuditLogTruncation, AuditRecord, DOMAIN,
};

/// Stable component name used for process lifecycle audit records.
pub const AUDIT_LOGS_COMPONENT: &str = "audit_logs";
/// Stable component name used for the buffered audit manager.
pub const AUDIT_MANAGER_COMPONENT: &str = "audit_manager";
/// Stable startup phase name for recording the process start event.
pub const SERVER_START_AUDIT_PHASE: &str = "server_start_audit";
/// Stable shutdown phase name for recording the process shutdown event.
pub const SERVER_SHUTDOWN_AUDIT_PHASE: &str = "server_shutdown_audit";
/// Stable shutdown phase name for flushing the buffered audit manager.
pub const AUDIT_MANAGER_FLUSH_SHUTDOWN_PHASE: &str = "audit_manager_flush";

/// Creates the full audit lifecycle component bundle used by product entrypoints.
///
/// `resources` is product-defined. It commonly contains a database connection
/// and runtime config snapshot. `record_server_start` and `record_server_shutdown`
/// record the product's own lifecycle audit entries. `flush_audit_manager` drains
/// the product's buffered audit writer. `shutdown_dependencies` names the
/// components that must finish before `server_shutdown` is recorded (for example
/// `aster_forge_mail::MAIL_OUTBOX_COMPONENT`); pass `&[]` when there are none.
/// The audit-manager flush runs after `AUDIT_LOGS_COMPONENT`.
pub fn audit_component<T, StartFn, StartFut, ShutdownFn, ShutdownFut, FlushFn, FlushFut>(
    resources: T,
    shutdown_dependencies: &'static [&'static str],
    record_server_start: StartFn,
    record_server_shutdown: ShutdownFn,
    flush_audit_manager: FlushFn,
) -> RuntimeComponentBundleRegistration<impl aster_forge_runtime::RuntimeComponentBundle>
where
    T: Clone + Send + 'static,
    StartFn: FnOnce(T) -> StartFut + Send + Sync + 'static,
    StartFut: Future<Output = Result<(), PhaseError>> + Send + 'static,
    ShutdownFn: FnOnce(T) -> ShutdownFut + Send + Sync + 'static,
    ShutdownFut: Future<Output = Result<(), PhaseError>> + Send + 'static,
    FlushFn: FnOnce(()) -> FlushFut + Send + Sync + 'static,
    FlushFut: Future<Output = Result<(), PhaseError>> + Send + 'static,
{
    let startup_resources = resources.clone();
    let server_start = server_start_audit_component(startup_resources, record_server_start);
    let server_shutdown =
        server_shutdown_audit_component(resources, shutdown_dependencies, record_server_shutdown);
    let audit_manager = audit_manager_component(flush_audit_manager);

    runtime_component(move |registry: &mut RuntimeComponentRegistry| {
        registry
            .register_bundle(server_start)
            .register_bundle(server_shutdown)
            .register_bundle(audit_manager);
    })
}

/// Creates the full audit lifecycle component for hooks that cannot fail.
///
/// This is the preferred entrypoint when product audit hooks already handle
/// write failures internally and return `()`. It registers the same component
/// graph as [`audit_component`], with the same explicit `shutdown_dependencies`,
/// without forcing every product to wrap each hook in `Ok(())`.
pub fn audit_component_infallible<
    T,
    StartFn,
    StartFut,
    ShutdownFn,
    ShutdownFut,
    FlushFn,
    FlushFut,
>(
    resources: T,
    shutdown_dependencies: &'static [&'static str],
    record_server_start: StartFn,
    record_server_shutdown: ShutdownFn,
    flush_audit_manager: FlushFn,
) -> RuntimeComponentBundleRegistration<impl aster_forge_runtime::RuntimeComponentBundle>
where
    T: Clone + Send + 'static,
    StartFn: FnOnce(T) -> StartFut + Send + Sync + 'static,
    StartFut: Future<Output = ()> + Send + 'static,
    ShutdownFn: FnOnce(T) -> ShutdownFut + Send + Sync + 'static,
    ShutdownFut: Future<Output = ()> + Send + 'static,
    FlushFn: FnOnce(()) -> FlushFut + Send + Sync + 'static,
    FlushFut: Future<Output = ()> + Send + 'static,
{
    audit_component(
        resources,
        shutdown_dependencies,
        move |resources| async move {
            record_server_start(resources).await;
            Ok(())
        },
        move |resources| async move {
            record_server_shutdown(resources).await;
            Ok(())
        },
        move |()| async move {
            flush_audit_manager(()).await;
            Ok(())
        },
    )
}

/// Creates the audit shutdown component bundle without the server-start phase.
///
/// Use this only when a product intentionally records server startup elsewhere.
/// Normal Aster services should use [`audit_component`] so startup, shutdown,
/// and manager flush share one lifecycle component. `shutdown_dependencies`
/// names the components that must finish before `server_shutdown` is recorded.
pub fn shutdown_audit_component<T, RecordFn, RecordFut, FlushFn, FlushFut>(
    resources: T,
    shutdown_dependencies: &'static [&'static str],
    record_server_shutdown: RecordFn,
    flush_audit_manager: FlushFn,
) -> RuntimeComponentBundleRegistration<impl aster_forge_runtime::RuntimeComponentBundle>
where
    T: Send + 'static,
    RecordFn: FnOnce(T) -> RecordFut + Send + Sync + 'static,
    RecordFut: Future<Output = Result<(), PhaseError>> + Send + 'static,
    FlushFn: FnOnce(()) -> FlushFut + Send + Sync + 'static,
    FlushFut: Future<Output = Result<(), PhaseError>> + Send + 'static,
{
    let server_shutdown =
        server_shutdown_audit_component(resources, shutdown_dependencies, record_server_shutdown);
    let audit_manager = audit_manager_component(flush_audit_manager);

    runtime_component(move |registry: &mut RuntimeComponentRegistry| {
        registry
            .register_bundle(server_shutdown)
            .register_bundle(audit_manager);
    })
}

/// Creates the server-start audit startup component.
pub fn server_start_audit_component<T, F, Fut>(
    resources: T,
    record_server_start: F,
) -> RuntimeComponentBundleRegistration<impl aster_forge_runtime::RuntimeComponentBundle>
where
    T: Send + 'static,
    F: FnOnce(T) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<(), PhaseError>> + Send + 'static,
{
    runtime_component(move |registry: &mut RuntimeComponentRegistry| {
        let mut start = Some((resources, record_server_start));
        registry.component_startup(
            AUDIT_LOGS_COMPONENT,
            RuntimeComponentKind::Product,
            SERVER_START_AUDIT_PHASE,
            StartupPhaseFailurePolicy::Required,
            move || {
                let start = start.take();
                async move {
                    let Some((resources, record_server_start)) = start else {
                        return Err(ServerStartAuditAlreadyRan.into());
                    };
                    record_server_start(resources).await
                }
            },
        );
    })
}

/// The server-start audit phase ran again after its first run consumed the resources.
#[derive(Debug, thiserror::Error)]
#[error("server start audit phase already ran")]
struct ServerStartAuditAlreadyRan;

/// Creates the server-shutdown audit component, recorded after every component in
/// `shutdown_dependencies` has shut down.
pub fn server_shutdown_audit_component<T, F, Fut>(
    resources: T,
    shutdown_dependencies: &'static [&'static str],
    record_server_shutdown: F,
) -> RuntimeComponentBundleRegistration<aster_forge_runtime::ShutdownResourceComponent<T>>
where
    T: Send + 'static,
    F: FnOnce(T) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<(), PhaseError>> + Send + 'static,
{
    aster_forge_runtime::shutdown_resource_component_after(
        AUDIT_LOGS_COMPONENT,
        RuntimeComponentKind::Product,
        SERVER_SHUTDOWN_AUDIT_PHASE,
        shutdown_dependencies,
        resources,
        record_server_shutdown,
    )
}

/// Creates the audit-manager flush component.
pub fn audit_manager_component<F, Fut>(
    flush_audit_manager: F,
) -> RuntimeComponentBundleRegistration<aster_forge_runtime::ShutdownResourceComponent<()>>
where
    F: FnOnce(()) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<(), PhaseError>> + Send + 'static,
{
    aster_forge_runtime::shutdown_resource_component_after(
        AUDIT_MANAGER_COMPONENT,
        RuntimeComponentKind::Product,
        AUDIT_MANAGER_FLUSH_SHUTDOWN_PHASE,
        &[AUDIT_LOGS_COMPONENT],
        (),
        flush_audit_manager,
    )
}

#[cfg(test)]
mod tests;
