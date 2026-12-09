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
