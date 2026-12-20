#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::{
    RuntimeComponentBundle, RuntimeComponentGraphError, RuntimeComponentKind,
    RuntimeComponentRegistry,
};
use crate::{
    HealthCheckOptions, HealthCheckScope, HealthCheckScopes, HealthComponentReport, HealthStatus,
    ShutdownPhaseStatus, StartupPhaseFailurePolicy,
};

#[tokio::test]
async fn registry_runs_component_health_checks_by_scope() {
    let mut registry = RuntimeComponentRegistry::new();
    registry
        .component("database")
        .kind(RuntimeComponentKind::Database)
        .health(
            "database",
            HealthCheckOptions::required(Some(Duration::from_secs(1)))
                .with_scopes(HealthCheckScopes::readiness_and_diagnostics()),
            || async { HealthComponentReport::healthy("database", "ok") },
        );
    registry
        .component("cache")
        .kind(RuntimeComponentKind::Cache)
        .health(
            "cache",
            HealthCheckOptions::optional(None).with_scopes(HealthCheckScopes::diagnostics()),
            || async { HealthComponentReport::degraded("cache", "fallback") },
        );

    let readiness = registry.run_health(HealthCheckScope::Readiness).await;
    let diagnostics = registry.run_health(HealthCheckScope::Diagnostics).await;

    assert_eq!(readiness.components.len(), 1);
    assert_eq!(readiness.components[0].name, "database");
    assert_eq!(diagnostics.components.len(), 2);
    assert_eq!(diagnostics.status(), HealthStatus::Degraded);
    assert_eq!(registry.descriptors()[0].health_checks[0].name, "database");
    assert_eq!(registry.descriptors()[1].health_checks[0].name, "cache");
}

#[tokio::test]
async fn registry_runs_component_startup_and_records_task_descriptors() {
    let startup_events = Arc::new(Mutex::new(Vec::new()));
    let mut registry = RuntimeComponentRegistry::new();
    registry
        .component("mail")
        .kind(RuntimeComponentKind::Mail)
        .startup("mail_templates", StartupPhaseFailurePolicy::Required, {
            let startup_events = Arc::clone(&startup_events);
            move || {
                let startup_events = Arc::clone(&startup_events);
                async move {
                    startup_events.lock().unwrap().push("mail_templates");
                    Ok(())
                }
            }
        });

    let report = registry
        .startup(&tokio_util::sync::CancellationToken::new())
        .await;

    assert!(!report.aborted());
    assert_eq!(
        startup_events.lock().unwrap().as_slice(),
        ["mail_templates"]
    );
    let descriptor = registry.descriptor("mail").expect("mail descriptor");
    assert_eq!(descriptor.startup[0].phase_name, "mail_templates");
    assert_eq!(
        descriptor.startup[0].failure_policy,
        StartupPhaseFailurePolicy::Required
    );
}

fn register_database_component(registry: &mut RuntimeComponentRegistry) {
    registry
        .component("database")
        .kind(RuntimeComponentKind::Database)
        .health("database", HealthCheckOptions::required(None), || async {
            HealthComponentReport::healthy("database", "ok")
        });
}

fn register_cache_component(registry: &mut RuntimeComponentRegistry) {
    registry
        .component("cache")
        .kind(RuntimeComponentKind::Cache)
        .depends_on("database")
        .health(
            "cache",
            HealthCheckOptions::optional(None).with_scopes(HealthCheckScopes::diagnostics()),
            || async { HealthComponentReport::healthy("cache", "ok") },
        );
}

#[tokio::test]
async fn registry_runs_shutdown_phases_in_dependency_order() {
    let order = Arc::new(Mutex::new(Vec::new()));
    let mut registry = RuntimeComponentRegistry::new();

    registry
        .component("database")
        .kind(RuntimeComponentKind::Database)
        .depends_on_all(&["tasks"])
        .shutdown("database", None, {
            let order = Arc::clone(&order);
            move || {
                let order = Arc::clone(&order);
                async move {
                    order.lock().unwrap().push("database");
                    Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe))?
                }
            }
        });
    registry
        .component("tasks")
        .kind(RuntimeComponentKind::Tasks)
        .shutdown("tasks", None, {
            let order = Arc::clone(&order);
            move || {
                let order = Arc::clone(&order);
                async move {
                    order.lock().unwrap().push("tasks");
                    Ok(())
                }
            }
        });

    let report = registry.shutdown().await;

    assert_eq!(order.lock().unwrap().as_slice(), ["tasks", "database"]);
    assert!(report.has_failures());
    assert!(report.phases[0].status.is_success());
    let ShutdownPhaseStatus::Failed(error) = &report.phases[1].status else {
        panic!("database close should fail");
    };
    let error = error.downcast_ref::<std::io::Error>();
    assert_eq!(
        error.map(std::io::Error::kind),
        Some(std::io::ErrorKind::BrokenPipe)
    );
    assert_eq!(
        registry
            .descriptor("database")
            .expect("database component should exist")
            .dependencies,
        vec!["tasks"]
    );
}

#[tokio::test]
async fn registry_runs_deep_shutdown_graph_before_dependents() {
    let order = Arc::new(Mutex::new(Vec::new()));
    let mut registry = RuntimeComponentRegistry::new();

    for (component, kind, dependencies) in [
        (
            "database",
            RuntimeComponentKind::Database,
            &["audit_manager"][..],
        ),
        (
            "audit_manager",
            RuntimeComponentKind::Product,
            &["audit_logs"][..],
        ),
        (
            "audit_logs",
            RuntimeComponentKind::Product,
            &["mail_outbox"][..],
        ),
        (
            "mail_outbox",
            RuntimeComponentKind::Mail,
            &["background_tasks"][..],
        ),
        ("background_tasks", RuntimeComponentKind::Tasks, &[][..]),
    ] {
        registry
            .component(component)
            .kind(kind)
            .depends_on_all(dependencies)
            .shutdown(component, None, {
                let order = Arc::clone(&order);
                move || {
                    let order = Arc::clone(&order);
                    async move {
                        order.lock().unwrap().push(component);
                        Ok(())
                    }
                }
            });
    }

    let report = registry.shutdown().await;

    assert!(!report.has_failures());
    assert_eq!(
        order.lock().unwrap().as_slice(),
        [
            "background_tasks",
            "mail_outbox",
            "audit_logs",
            "audit_manager",
            "database"
        ]
    );
    assert_eq!(
        report
            .phases
            .iter()
            .map(|phase| phase.name)
            .collect::<Vec<_>>(),
        vec![
            "background_tasks",
            "mail_outbox",
            "audit_logs",
            "audit_manager",
            "database"
        ]
    );
}

#[tokio::test]
async fn registry_runs_all_shutdown_phases_of_one_component_in_registration_order() {
    let order = Arc::new(Mutex::new(Vec::new()));
    let mut registry = RuntimeComponentRegistry::new();

    {
        let mut component = registry.component("audit");
        for phase_name in ["audit_stop", "audit_flush", "audit_close"] {
            component.shutdown(phase_name, None, {
                let order = Arc::clone(&order);
                move || {
                    let order = Arc::clone(&order);
                    async move {
                        order.lock().unwrap().push(phase_name);
                        Ok(())
                    }
                }
            });
        }
    }

    let report = registry.shutdown().await;

    assert!(!report.has_failures());
    assert_eq!(
        order.lock().unwrap().as_slice(),
        ["audit_stop", "audit_flush", "audit_close"]
    );
    assert_eq!(
        report
            .phases
            .iter()
            .map(|phase| phase.name)
            .collect::<Vec<_>>(),
        vec!["audit_stop", "audit_flush", "audit_close"]
    );
    assert_eq!(
        registry
            .descriptor("audit")
            .expect("audit component should exist")
            .shutdown
            .iter()
            .map(|descriptor| descriptor.phase_name)
            .collect::<Vec<_>>(),
        vec!["audit_stop", "audit_flush", "audit_close"]
    );
}

#[tokio::test]
async fn registry_runs_dependency_phases_before_all_dependent_phases() {
    let order = Arc::new(Mutex::new(Vec::new()));
    let mut registry = RuntimeComponentRegistry::new();

    {
        let mut database = registry.component("database");
        for phase_name in ["database_stop", "database_close"] {
            database.shutdown(phase_name, None, {
                let order = Arc::clone(&order);
                move || {
                    let order = Arc::clone(&order);
                    async move {
                        order.lock().unwrap().push(phase_name);
                        Ok(())
                    }
                }
            });
        }
    }
    {
        let mut audit = registry.component("audit");
        audit.depends_on("database");
        for phase_name in ["audit_flush", "audit_close"] {
            audit.shutdown(phase_name, None, {
                let order = Arc::clone(&order);
                move || {
                    let order = Arc::clone(&order);
                    async move {
                        order.lock().unwrap().push(phase_name);
                        Ok(())
                    }
                }
            });
        }
    }

    let report = registry.shutdown().await;

    assert!(!report.has_failures());
    assert_eq!(
        order.lock().unwrap().as_slice(),
        [
            "database_stop",
            "database_close",
            "audit_flush",
            "audit_close"
        ]
    );
}

#[tokio::test]
async fn duplicate_shutdown_phase_registration_is_refused_by_validate() {
    let order = Arc::new(Mutex::new(Vec::new()));
    let logs = aster_forge_logging::test_support::CapturedLogs::new();

    let mut registry = RuntimeComponentRegistry::new();
    logs.capture(|| {
        let mut component = registry.component("audit");
        for run in [1_u8, 2] {
            component.shutdown("audit_flush", None, {
                let order = Arc::clone(&order);
                move || {
                    let order = Arc::clone(&order);
                    async move {
                        order.lock().unwrap().push(run);
                        Ok(())
                    }
                }
            });
        }
        // A later registration does not replace the first refusal.
        registry
            .component("audit")
            .shutdown("audit_close", None, || async { Ok(()) });
    });

    assert!(
        logs.events().is_empty(),
        "a refusal is returned, not logged"
    );
    assert_eq!(
        registry.validate(),
        Err(RuntimeComponentGraphError::DuplicateShutdownPhase {
            component: "audit",
            phase: "audit_flush",
        })
    );
    let shutdown = &registry.descriptor("audit").unwrap().shutdown;
    assert_eq!(
        shutdown
            .iter()
            .map(|phase| phase.phase_name)
            .collect::<Vec<_>>(),
        ["audit_flush", "audit_close"],
        "the refused registration is not recorded"
    );

    let report = registry.shutdown().await;
    assert_eq!(order.lock().unwrap().as_slice(), [1]);
    assert_eq!(report.phases.len(), 2);
}

#[tokio::test]
async fn registry_ignores_shutdown_dependencies_without_shutdown_phase() {
    let order = Arc::new(Mutex::new(Vec::new()));
    let mut registry = RuntimeComponentRegistry::new();

    registry
        .component("cache")
        .kind(RuntimeComponentKind::Cache);
    registry
        .component("database")
        .kind(RuntimeComponentKind::Database)
        .depends_on("cache")
        .shutdown("database", None, {
            let order = Arc::clone(&order);
            move || {
                let order = Arc::clone(&order);
                async move {
                    order.lock().unwrap().push("database");
                    Ok(())
                }
            }
        });

    let report = registry.shutdown().await;

    assert!(!report.has_failures());
    assert_eq!(order.lock().unwrap().as_slice(), ["database"]);
    assert_eq!(report.phases.len(), 1);
    assert_eq!(report.phases[0].name, "database");
}

#[test]
fn registry_validate_rejects_missing_component_dependencies() {
    let mut registry = RuntimeComponentRegistry::new();
    registry
        .component("database")
        .kind(RuntimeComponentKind::Database)
        .depends_on("cache");

    let error = registry
        .validate()
        .expect_err("missing dependency should fail validation");

    assert_eq!(
        error,
        crate::RuntimeComponentGraphError::MissingDependency {
            component: "database",
            dependency: "cache"
        }
    );
}

#[test]
fn registry_validate_rejects_dependency_cycles() {
    let mut registry = RuntimeComponentRegistry::new();
    registry.component("database").depends_on("audit");
    registry.component("audit").depends_on("database");

    let error = registry
        .validate()
        .expect_err("dependency cycle should fail validation");

    assert_eq!(
        error,
        crate::RuntimeComponentGraphError::Cycle {
            cycle: vec!["database", "audit", "database"]
        }
    );
    let text = "runtime component dependency cycle detected: database -> audit -> database";
    assert_eq!(error.to_string(), text);
}

#[tokio::test]
async fn registry_shutdown_dependency_cycle_does_not_repeat_phases() {
    let order = Arc::new(Mutex::new(Vec::new()));
    let mut registry = RuntimeComponentRegistry::new();

    for (component, dependency) in [("database", "audit"), ("audit", "database")] {
        registry
            .component(component)
            .kind(RuntimeComponentKind::Product)
            .depends_on(dependency)
            .shutdown(component, None, {
                let order = Arc::clone(&order);
                move || {
                    let order = Arc::clone(&order);
                    async move {
                        order.lock().unwrap().push(component);
                        Ok(())
                    }
                }
            });
    }

    let report = registry.shutdown().await;
    let order = order.lock().unwrap();

    assert!(!report.has_failures());
    assert_eq!(order.len(), 2);
    assert!(order.contains(&"database"));
    assert!(order.contains(&"audit"));
    assert_eq!(report.phases.len(), 2);
}

#[tokio::test]
async fn registry_shutdown_once_consumes_owned_value_once() {
    let values = Arc::new(Mutex::new(Vec::new()));
    let mut registry = RuntimeComponentRegistry::new();

    registry
        .component("database")
        .kind(RuntimeComponentKind::Database)
        .shutdown_once("database", None, "writer", {
            let values = Arc::clone(&values);
            move |value| async move {
                values.lock().unwrap().push(value);
                Ok(())
            }
        });

    let first = registry.shutdown().await;
    let second = registry.shutdown().await;

    assert!(!first.has_failures());
    assert!(!second.has_failures());
    assert_eq!(values.lock().unwrap().as_slice(), ["writer"]);
    assert_eq!(
        registry
            .descriptor("database")
            .map(|descriptor| descriptor.kind),
        Some(RuntimeComponentKind::Database)
    );
}

struct TestShutdownBundle {
    values: Arc<Mutex<Vec<&'static str>>>,
}

impl RuntimeComponentBundle for TestShutdownBundle {
    fn register(self, registry: &mut RuntimeComponentRegistry, _: crate::Registration) {
        registry
            .component("audit")
            .kind(RuntimeComponentKind::Product)
            .shutdown("audit", None, {
                let values = Arc::clone(&self.values);
                move || {
                    let values = Arc::clone(&values);
                    async move {
                        values.lock().unwrap().push("audit");
                        Ok(())
                    }
                }
            });
        registry
            .component("database")
            .kind(RuntimeComponentKind::Database)
            .depends_on("audit")
            .shutdown_once("database", None, self.values, |values| async move {
                values.lock().unwrap().push("database");
                Ok(())
            });
    }
}

#[tokio::test]
async fn registry_accepts_owned_component_bundle() {
    let values = Arc::new(Mutex::new(Vec::new()));
    let mut registry = RuntimeComponentRegistry::new();
    registry.register_bundle(TestShutdownBundle {
        values: Arc::clone(&values),
    });

    assert_eq!(registry.len(), 2);
    assert_eq!(
        registry
            .descriptor("database")
            .expect("database descriptor should exist")
            .dependencies,
        vec!["audit"]
    );

    let report = registry.shutdown().await;

    assert!(!report.has_failures());
    assert_eq!(values.lock().unwrap().as_slice(), ["audit", "database"]);
}

#[test]
fn registry_accepts_closure_component_bundle() {
    let mut registry = RuntimeComponentRegistry::new();
    registry.register_bundle(|registry: &mut RuntimeComponentRegistry| {
        register_database_component(registry);
    });

    assert_eq!(registry.len(), 1);
    assert_eq!(registry.descriptors()[0].name, "database");
}

#[test]
fn registry_register_bundle_chains_multiple_component_bundles() {
    let mut registry = RuntimeComponentRegistry::new();
    registry
        .register_bundle(register_database_component)
        .register_bundle(register_cache_component);

    assert_eq!(registry.len(), 2);
    assert_eq!(registry.descriptors()[0].name, "database");
    assert_eq!(registry.descriptors()[1].name, "cache");
}

#[tokio::test]
async fn registry_can_shutdown_registered_component_bundle() {
    let values = Arc::new(Mutex::new(Vec::new()));

    let mut registry = RuntimeComponentRegistry::new();
    registry.register_bundle(TestShutdownBundle {
        values: Arc::clone(&values),
    });
    let report = registry.shutdown().await;

    assert!(!report.has_failures());
    assert_eq!(values.lock().unwrap().as_slice(), ["audit", "database"]);
}

fn ok_phase(
    event: &'static str,
    events: &Arc<Mutex<Vec<&'static str>>>,
) -> impl FnMut() -> std::future::Ready<Result<(), crate::PhaseError>> + Send + 'static {
    let events = Arc::clone(events);
    move || {
        events.lock().unwrap().push(event);
        std::future::ready(Ok(()))
    }
}

#[tokio::test]
async fn shutdown_runs_only_for_components_whose_startup_began() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut registry = RuntimeComponentRegistry::new();

    // "database" has two startup phases: the first completes, the second is never reached
    // because "cache" fails in between. It started, so its shutdown phase must run.
    registry
        .component("database")
        .kind(RuntimeComponentKind::Database)
        .startup(
            "database_connect",
            StartupPhaseFailurePolicy::Required,
            ok_phase("database_connect", &events),
        )
        .shutdown("database_close", None, ok_phase("database_close", &events));
    // "cache" fails its required startup phase; the phase began, so its shutdown runs.
    registry
        .component("cache")
        .kind(RuntimeComponentKind::Cache)
        .startup(
            "cache_connect",
            StartupPhaseFailurePolicy::Required,
            || async { Err("cache unavailable".into()) },
        )
        .shutdown("cache_close", None, ok_phase("cache_close", &events));
    registry.component("database").startup(
        "database_verify",
        StartupPhaseFailurePolicy::Required,
        || async { panic!("database_verify must not run after cache_connect aborted") },
    );
    // "audit" is registered after the abort point: none of its startup phases begin, so its
    // shutdown phase is skipped.
    registry
        .component("audit")
        .kind(RuntimeComponentKind::Product)
        .startup(
            "audit_start",
            StartupPhaseFailurePolicy::Required,
            || async { panic!("audit_start must not run after cache_connect aborted") },
        )
        .shutdown("audit_close", None, ok_phase("audit_close", &events));
    // A shutdown-only component always shuts down.
    registry
        .component("resource")
        .kind(RuntimeComponentKind::Product)
        .shutdown("resource_close", None, ok_phase("resource_close", &events));

    let report = registry
        .startup(&tokio_util::sync::CancellationToken::new())
        .await;
    assert!(report.aborted());
    let shutdown = registry.shutdown().await;

    assert_eq!(
        shutdown
            .phases
            .iter()
            .map(|phase| phase.name)
            .collect::<Vec<_>>(),
        ["database_close", "cache_close", "resource_close"],
        "the never-started audit component is absent from the shutdown report"
    );
    assert_eq!(
        events.lock().unwrap().as_slice(),
        [
            "database_connect",
            "database_close",
            "cache_close",
            "resource_close"
        ]
    );
}

#[tokio::test]
async fn shutdown_runs_for_a_component_whose_hung_startup_phase_was_cancelled() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let entered = Arc::new(tokio::sync::Notify::new());
    let mut registry = RuntimeComponentRegistry::new();
    registry
        .component("first")
        .startup("first_connect", StartupPhaseFailurePolicy::Required, {
            let events = Arc::clone(&events);
            let entered = Arc::clone(&entered);
            move || {
                let events = Arc::clone(&events);
                let entered = Arc::clone(&entered);
                async move {
                    events.lock().unwrap().push("first_started");
                    entered.notify_one();
                    std::future::pending::<Result<(), crate::PhaseError>>().await
                }
            }
        })
        .shutdown("first_close", None, {
            let events = Arc::clone(&events);
            move || {
                let events = Arc::clone(&events);
                async move {
                    events.lock().unwrap().push("first_close");
                    Ok(())
                }
            }
        });
    registry
        .component("later")
        .startup(
            "later_connect",
            StartupPhaseFailurePolicy::Required,
            || async { panic!("later_connect must not run after cancellation") },
        )
        .shutdown("later_close", None, {
            let events = Arc::clone(&events);
            move || {
                let events = Arc::clone(&events);
                async move {
                    events.lock().unwrap().push("later_close");
                    Ok(())
                }
            }
        });
    let shutdown = tokio_util::sync::CancellationToken::new();
    let canceller = tokio::spawn({
        let shutdown = shutdown.clone();
        let entered = Arc::clone(&entered);
        async move {
            entered.notified().await;
            shutdown.cancel();
        }
    });
    let report = registry.startup(&shutdown).await;
    canceller.await.unwrap();
    assert!(report.was_cancelled());
    let shutdown_report = registry.shutdown().await;
    assert_eq!(
        shutdown_report
            .phases
            .iter()
            .map(|phase| phase.name)
            .collect::<Vec<_>>(),
        ["first_close"],
        "the hung component started; the later component never did"
    );
    assert_eq!(
        events.lock().unwrap().as_slice(),
        ["first_started", "first_close"]
    );
}

mod phase_logging;
