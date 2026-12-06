use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use tokio_util::sync::CancellationToken;

use std::error::Error as _;
use std::time::Duration;

use super::{AsterRuntime, AsterRuntimeError, RuntimeServiceComponent, ServiceLifecycle};
use crate::{RuntimeComponentBundle, RuntimeComponentKind, RuntimeComponentRegistry};

/// Typed phase error with its own source, as a product store error would be.
#[derive(Debug, thiserror::Error)]
#[error("test resource unavailable")]
struct TestResourceError {
    #[source]
    source: std::io::Error,
}

async fn connect_test_resource() -> Result<(), TestResourceError> {
    Err(TestResourceError {
        source: std::io::Error::from(std::io::ErrorKind::ConnectionRefused),
    })
}

fn test_service() -> RuntimeServiceComponent<std::future::Ready<()>> {
    RuntimeServiceComponent::new(
        "http",
        RuntimeComponentKind::Core,
        std::future::ready(()),
        CancellationToken::default(),
        || async {},
    )
}

/// Asserts that `error`'s source is the phase's [`TestResourceError`], with its own chain intact.
fn assert_test_resource_source(error: &AsterRuntimeError) {
    let source = error
        .source()
        .and_then(|source| source.downcast_ref::<TestResourceError>())
        .expect("the phase error keeps its original type");
    assert_eq!(source.source.kind(), std::io::ErrorKind::ConnectionRefused);
    assert!(
        source
            .source()
            .is_some_and(|inner| inner.is::<std::io::Error>())
    );
}

#[tokio::test]
async fn lifecycle_runs_after_stop_and_returns_server_result() {
    let after_stop_ran = Arc::new(AtomicBool::new(false));
    let observed_after_stop = Arc::clone(&after_stop_ran);

    let result = ServiceLifecycle::new(
        async { Ok::<_, &'static str>(42) },
        CancellationToken::default(),
    )
    .run(
        || async {},
        move || {
            let observed_after_stop = Arc::clone(&observed_after_stop);
            async move {
                observed_after_stop.store(true, Ordering::SeqCst);
            }
        },
    )
    .await;

    assert_eq!(result, Ok(42));
    assert!(after_stop_ran.load(Ordering::SeqCst));
}

struct TestShutdownComponent {
    events: Arc<std::sync::Mutex<Vec<&'static str>>>,
}

impl RuntimeComponentBundle for TestShutdownComponent {
    fn register(self, registry: &mut RuntimeComponentRegistry) {
        registry.component_shutdown(
            "test",
            RuntimeComponentKind::Product,
            "test_shutdown",
            None,
            move || {
                let events = Arc::clone(&self.events);
                async move {
                    events.lock().unwrap().push("component");
                    Ok(())
                }
            },
        );
    }
}

#[tokio::test]
async fn aster_runtime_runs_before_shutdown_and_registered_components() {
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    let before_events = Arc::clone(&events);
    let component_events = Arc::clone(&events);

    let result = AsterRuntime::builder()
        .component(RuntimeServiceComponent::new(
            "http",
            RuntimeComponentKind::Core,
            async { Ok::<_, &'static str>(7) },
            CancellationToken::default(),
            || async {},
        ))
        .before_shutdown(move || {
            let before_events = Arc::clone(&before_events);
            async move {
                before_events.lock().unwrap().push("before");
            }
        })
        .component(crate::runtime_component(TestShutdownComponent {
            events: component_events,
        }))
        .run()
        .await
        .expect("runtime should run");

    assert_eq!(result, Ok(7));
    assert_eq!(events.lock().unwrap().as_slice(), ["before", "component"]);
}

#[tokio::test]
async fn aster_runtime_runs_component_shutdown_when_startup_aborts() {
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    let started_events = Arc::clone(&events);
    let shutdown_events = Arc::clone(&events);

    let result = AsterRuntime::builder()
        .component(RuntimeServiceComponent::new(
            "http",
            RuntimeComponentKind::Core,
            std::future::pending::<()>(),
            CancellationToken::default(),
            || async {},
        ))
        .component(crate::runtime_component(
            move |registry: &mut RuntimeComponentRegistry| {
                registry.component_startup(
                    "database",
                    RuntimeComponentKind::Core,
                    "database_connect",
                    crate::StartupPhaseFailurePolicy::Required,
                    move || {
                        let started_events = Arc::clone(&started_events);
                        async move {
                            started_events.lock().unwrap().push("database_started");
                            Ok(())
                        }
                    },
                );
                registry.component_shutdown(
                    "database",
                    RuntimeComponentKind::Core,
                    "database_close",
                    None,
                    move || {
                        let shutdown_events = Arc::clone(&shutdown_events);
                        async move {
                            shutdown_events.lock().unwrap().push("database_shutdown");
                            Ok(())
                        }
                    },
                );
                registry.component_startup(
                    "cache",
                    RuntimeComponentKind::Core,
                    "cache_connect",
                    crate::StartupPhaseFailurePolicy::Required,
                    || async {
                        connect_test_resource().await?;
                        Ok(())
                    },
                );
            },
        ))
        .run()
        .await;

    let Err(error) = result else {
        panic!("required startup failure should abort the runtime");
    };
    assert!(matches!(
        error,
        AsterRuntimeError::Startup {
            phase: "cache_connect",
            ..
        }
    ));
    // Display names the phase only; the phase's own text stays in `source()`.
    assert_eq!(
        error.to_string(),
        "runtime startup aborted by required phase cache_connect"
    );
    assert_test_resource_source(&error);
    // The component that completed startup must still receive its shutdown phase,
    // and the never-started service future must stay untouched.
    assert_eq!(
        events.lock().unwrap().as_slice(),
        ["database_started", "database_shutdown"]
    );
}

#[tokio::test]
async fn aster_runtime_builder_shares_shutdown_token_with_components() {
    let observed = Arc::new(AtomicBool::new(false));
    let observed_component = Arc::clone(&observed);

    let result = AsterRuntime::builder()
        .component(crate::runtime_component_with_shutdown(|shutdown| {
            let component_token = shutdown.clone();
            RuntimeServiceComponent::new(
                "http",
                RuntimeComponentKind::Core,
                async move {
                    component_token.cancel();
                    Ok::<_, &'static str>(())
                },
                shutdown,
                || async {},
            )
        }))
        .component(crate::runtime_component_with_shutdown(|shutdown| {
            crate::runtime_component(move |registry: &mut RuntimeComponentRegistry| {
                registry.component_shutdown(
                    "observer",
                    RuntimeComponentKind::Product,
                    "observe_shared_shutdown",
                    None,
                    move || {
                        let observed_component = Arc::clone(&observed_component);
                        let shutdown = shutdown.clone();
                        async move {
                            observed_component.store(shutdown.is_cancelled(), Ordering::SeqCst);
                            Ok(())
                        }
                    },
                );
            })
        }))
        .run()
        .await
        .expect("runtime should run");

    assert_eq!(result, Ok(()));
    assert!(observed.load(Ordering::SeqCst));
}

#[test]
fn aster_runtime_requires_service_component() {
    let result = AsterRuntime::builder().build();
    assert!(matches!(result, Err(AsterRuntimeError::MissingService)));
}

#[test]
fn aster_runtime_rejects_duplicate_service_components() {
    let result = AsterRuntime::builder()
        .component(RuntimeServiceComponent::new(
            "http",
            RuntimeComponentKind::Core,
            async {},
            CancellationToken::default(),
            || async {},
        ))
        .component(RuntimeServiceComponent::new(
            "worker",
            RuntimeComponentKind::Core,
            async {},
            CancellationToken::default(),
            || async {},
        ))
        .build();

    assert!(matches!(result, Err(AsterRuntimeError::DuplicateService)));
}

#[test]
fn aster_runtime_rejects_invalid_component_graph() {
    let result = AsterRuntime::builder()
        .component(RuntimeServiceComponent::new(
            "http",
            RuntimeComponentKind::Core,
            async {},
            CancellationToken::default(),
            || async {},
        ))
        .component(crate::runtime_component(
            |registry: &mut RuntimeComponentRegistry| {
                registry.component("database").depends_on("missing");
            },
        ))
        .build();

    let Err(error) = result else {
        panic!("a missing dependency should fail the build");
    };
    assert!(matches!(
        error,
        AsterRuntimeError::ComponentGraph {
            source: crate::RuntimeComponentGraphError::MissingDependency {
                component: "database",
                dependency: "missing"
            }
        }
    ));
    assert_eq!(error.to_string(), "runtime component graph is invalid");
    assert!(
        error
            .source()
            .is_some_and(|source| source.is::<crate::RuntimeComponentGraphError>())
    );
}

#[tokio::test]
async fn aster_runtime_shutdown_error_names_first_failed_phase_and_keeps_its_source() {
    let result = AsterRuntime::builder()
        .component(test_service())
        .component(crate::runtime_component(
            |registry: &mut RuntimeComponentRegistry| {
                registry.component_shutdown(
                    "cache",
                    RuntimeComponentKind::Cache,
                    "cache_close",
                    None,
                    || async {
                        connect_test_resource().await?;
                        Ok(())
                    },
                );
                registry.component_shutdown(
                    "database",
                    RuntimeComponentKind::Database,
                    "database_close",
                    None,
                    || async { Err("close failed".into()) },
                );
            },
        ))
        .run()
        .await;

    let Err(error) = result else {
        panic!("a failed shutdown phase should fail the run");
    };
    let AsterRuntimeError::Shutdown { phase, report, .. } = &error else {
        panic!("expected a shutdown error, got {error:?}");
    };
    assert_eq!(*phase, "cache_close");
    assert_eq!(report.phases.len(), 2);
    assert!(report.phases[1].status.is_failure());
    assert_eq!(
        error.to_string(),
        "runtime shutdown completed with failed phases, first failed phase cache_close"
    );
    assert_test_resource_source(&error);
}

#[tokio::test]
async fn aster_runtime_shutdown_timeout_has_no_source() {
    let result = AsterRuntime::builder()
        .component(test_service())
        .component(crate::runtime_component(
            |registry: &mut RuntimeComponentRegistry| {
                registry.component_shutdown(
                    "cache",
                    RuntimeComponentKind::Cache,
                    "cache_close",
                    Some(Duration::from_millis(1)),
                    || std::future::pending(),
                );
            },
        ))
        .run()
        .await;

    let Err(error) = result else {
        panic!("a timed out shutdown phase should fail the run");
    };
    assert!(matches!(
        error,
        AsterRuntimeError::Shutdown {
            phase: "cache_close",
            source: None,
            ..
        }
    ));
    assert!(error.source().is_none());
}

#[test]
fn shutdown_resource_component_registers_dependencies_and_shutdown() {
    let registry = RuntimeComponentRegistry::configured(|registry| {
        crate::shutdown_resource_component_after(
            "mail_outbox",
            RuntimeComponentKind::Mail,
            "mail_outbox_drain",
            &["background_tasks"],
            42_u8,
            |_| async { Ok(()) },
        )
        .register(registry);
    });

    let descriptor = registry
        .descriptor("mail_outbox")
        .expect("shutdown resource component should be registered");
    assert_eq!(descriptor.kind, RuntimeComponentKind::Mail);
    assert_eq!(descriptor.dependencies, vec!["background_tasks"]);
    assert_eq!(
        descriptor
            .shutdown
            .first()
            .expect("shutdown phase should be registered")
            .phase_name,
        "mail_outbox_drain"
    );
}

#[tokio::test]
async fn completed_panicking_signal_listener_is_joined_and_logged() {
    let task = tokio::spawn(async { panic!("signal callback failed") });
    tokio::task::yield_now().await;
    super::RuntimeSignalTask(task).cancel_and_join().await;
}
