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
mod recovery_file;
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
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use aster_forge_runtime::RuntimeComponentBundle;

    use super::{
        AUDIT_LOGS_COMPONENT, AUDIT_MANAGER_COMPONENT, AUDIT_MANAGER_FLUSH_SHUTDOWN_PHASE,
        SERVER_SHUTDOWN_AUDIT_PHASE, SERVER_START_AUDIT_PHASE, audit_component,
        audit_component_infallible, audit_manager_component, server_shutdown_audit_component,
        server_start_audit_component, shutdown_audit_component,
    };

    /// No dependency is implied: an empty list registers none.
    #[test]
    fn server_shutdown_audit_component_registers_without_dependencies() {
        let registry = aster_forge_runtime::RuntimeComponentRegistry::configured(|registry| {
            server_shutdown_audit_component((), &[], |()| async { Ok(()) }).register(registry);
        });

        let descriptor = registry
            .descriptor(AUDIT_LOGS_COMPONENT)
            .expect("audit logs component should be registered");
        assert_eq!(
            descriptor.kind,
            aster_forge_runtime::RuntimeComponentKind::Product
        );
        assert_eq!(descriptor.dependencies, [] as [&str; 0]);
        assert_eq!(
            descriptor
                .shutdown
                .first()
                .expect("audit logs shutdown should be registered")
                .phase_name,
            SERVER_SHUTDOWN_AUDIT_PHASE
        );
    }

    #[test]
    fn server_shutdown_audit_component_registers_caller_dependencies() {
        let registry = aster_forge_runtime::RuntimeComponentRegistry::configured(|registry| {
            server_shutdown_audit_component((), &["background_tasks", "mail_outbox"], |()| async {
                Ok(())
            })
            .register(registry);
        });

        let descriptor = registry
            .descriptor(AUDIT_LOGS_COMPONENT)
            .expect("audit logs component should be registered");
        assert_eq!(
            descriptor.dependencies,
            vec!["background_tasks", "mail_outbox"]
        );
    }

    #[tokio::test]
    async fn server_start_audit_component_registers_and_runs_startup_phase() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_for_start = calls.clone();
        let mut registry = aster_forge_runtime::RuntimeComponentRegistry::configured(|registry| {
            server_start_audit_component((), move |()| {
                let calls = calls_for_start.clone();
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }
            })
            .register(registry);
        });

        let descriptor = registry
            .descriptor(AUDIT_LOGS_COMPONENT)
            .expect("audit logs component should be registered");
        assert_eq!(descriptor.startup.len(), 1);
        assert_eq!(descriptor.startup[0].phase_name, SERVER_START_AUDIT_PHASE);

        let report = registry.startup().await;

        assert!(!report.aborted());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn audit_manager_component_registers_after_audit_logs() {
        let registry = aster_forge_runtime::RuntimeComponentRegistry::configured(|registry| {
            audit_manager_component(|()| async { Ok(()) }).register(registry);
        });

        let descriptor = registry
            .descriptor(AUDIT_MANAGER_COMPONENT)
            .expect("audit manager component should be registered");
        assert_eq!(descriptor.dependencies, vec![AUDIT_LOGS_COMPONENT]);
        assert_eq!(
            descriptor
                .shutdown
                .first()
                .expect("audit manager shutdown should be registered")
                .phase_name,
            AUDIT_MANAGER_FLUSH_SHUTDOWN_PHASE
        );
    }

    #[tokio::test]
    async fn audit_component_registers_startup_shutdown_and_manager_flush() {
        let order = Arc::new(std::sync::Mutex::new(Vec::new()));
        let order_for_start = order.clone();
        let order_for_record = order.clone();
        let order_for_flush = order.clone();

        let mut registry = aster_forge_runtime::RuntimeComponentRegistry::configured(|registry| {
            audit_component(
                (),
                &[],
                move |()| {
                    let order = order_for_start.clone();
                    async move {
                        order
                            .lock()
                            .expect("audit component test order should lock")
                            .push("start");
                        Ok(())
                    }
                },
                move |()| {
                    let order = order_for_record.clone();
                    async move {
                        order
                            .lock()
                            .expect("audit component test order should lock")
                            .push("record");
                        Ok(())
                    }
                },
                move |()| {
                    let order = order_for_flush.clone();
                    async move {
                        order
                            .lock()
                            .expect("audit component test order should lock")
                            .push("flush");
                        Ok(())
                    }
                },
            )
            .register(registry);
        });

        let startup_report = registry.startup().await;
        assert!(!startup_report.aborted());
        let shutdown_report = registry.shutdown().await;

        assert!(!shutdown_report.has_failures());
        assert_eq!(
            order
                .lock()
                .expect("audit component test order should lock")
                .as_slice(),
            ["start", "record", "flush"]
        );
    }

    #[tokio::test]
    async fn infallible_audit_component_runs_unit_returning_hooks_in_order() {
        let order = Arc::new(std::sync::Mutex::new(Vec::new()));
        let order_for_start = order.clone();
        let order_for_record = order.clone();
        let order_for_flush = order.clone();

        let mut registry = aster_forge_runtime::RuntimeComponentRegistry::configured(|registry| {
            audit_component_infallible(
                (),
                &[],
                move |()| {
                    let order = order_for_start.clone();
                    async move {
                        order
                            .lock()
                            .expect("audit component test order should lock")
                            .push("start");
                    }
                },
                move |()| {
                    let order = order_for_record.clone();
                    async move {
                        order
                            .lock()
                            .expect("audit component test order should lock")
                            .push("record");
                    }
                },
                move |()| {
                    let order = order_for_flush.clone();
                    async move {
                        order
                            .lock()
                            .expect("audit component test order should lock")
                            .push("flush");
                    }
                },
            )
            .register(registry);
        });

        let startup_report = registry.startup().await;
        assert!(!startup_report.aborted());
        let shutdown_report = registry.shutdown().await;

        assert!(!shutdown_report.has_failures());
        assert_eq!(
            order
                .lock()
                .expect("audit component test order should lock")
                .as_slice(),
            ["start", "record", "flush"]
        );
    }

    #[test]
    fn audit_component_registers_shutdown_dependencies() {
        let registry = aster_forge_runtime::RuntimeComponentRegistry::configured(|registry| {
            audit_component(
                (),
                &["mail_outbox"],
                |()| async { Ok(()) },
                |()| async { Ok(()) },
                |()| async { Ok(()) },
            )
            .register(registry);
        });

        let descriptor = registry
            .descriptor(AUDIT_LOGS_COMPONENT)
            .expect("audit logs component should be registered");
        assert_eq!(descriptor.dependencies, vec!["mail_outbox"]);
    }

    #[test]
    fn infallible_audit_component_registers_shutdown_dependencies() {
        let registry = aster_forge_runtime::RuntimeComponentRegistry::configured(|registry| {
            audit_component_infallible(
                (),
                &["background_tasks"],
                |()| async {},
                |()| async {},
                |()| async {},
            )
            .register(registry);
        });

        let descriptor = registry
            .descriptor(AUDIT_LOGS_COMPONENT)
            .expect("audit logs component should be registered");
        assert_eq!(descriptor.dependencies, vec!["background_tasks"]);
    }

    #[tokio::test]
    async fn shutdown_audit_component_runs_shutdown_record_before_manager_flush() {
        let order = Arc::new(std::sync::Mutex::new(Vec::new()));
        let order_for_record = order.clone();
        let order_for_flush = order.clone();

        let mut registry = aster_forge_runtime::RuntimeComponentRegistry::new();
        registry.register_bundle(shutdown_audit_component(
            (),
            &[],
            move |()| {
                let order = order_for_record.clone();
                async move {
                    order
                        .lock()
                        .expect("audit component test order should lock")
                        .push("record");
                    Ok(())
                }
            },
            move |()| {
                let order = order_for_flush.clone();
                async move {
                    order
                        .lock()
                        .expect("audit component test order should lock")
                        .push("flush");
                    Ok(())
                }
            },
        ));
        let report = registry.shutdown().await;

        assert!(!report.has_failures());
        assert_eq!(
            order
                .lock()
                .expect("audit component test order should lock")
                .as_slice(),
            ["record", "flush"]
        );
    }
}
