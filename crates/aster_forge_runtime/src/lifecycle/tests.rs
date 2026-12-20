#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use tokio_util::sync::CancellationToken;

use std::error::Error as _;
use std::time::Duration;
use tokio::time::timeout;

use super::{AsterRuntime, AsterRuntimeError, RuntimeServiceComponent};
use crate::{RuntimeComponentBundle, RuntimeComponentKind, RuntimeComponentRegistry};

/// Typed phase error with its own source, as a product store error would be.
#[derive(Debug, thiserror::Error)]
#[error("test resource unavailable")]
struct TestResourceError {
    #[source]
    source: std::io::Error,
}

fn connect_test_resource() -> Result<(), TestResourceError> {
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
            .is_some_and(<dyn std::error::Error>::is::<std::io::Error>)
    );
}

struct TestShutdownComponent {
    events: Arc<std::sync::Mutex<Vec<&'static str>>>,
}

impl RuntimeComponentBundle for TestShutdownComponent {
    fn register(self, registry: &mut RuntimeComponentRegistry, _: crate::Registration) {
        registry
            .component("test")
            .kind(RuntimeComponentKind::Product)
            .shutdown("test_shutdown", None, move || {
                let events = Arc::clone(&self.events);
                async move {
                    events.lock().unwrap().push("component");
                    Ok(())
                }
            });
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
        .component(TestShutdownComponent {
            events: component_events,
        })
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
        .component(move |registry: &mut RuntimeComponentRegistry| {
            registry
                .component("database")
                .kind(RuntimeComponentKind::Core)
                .startup(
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
            registry
                .component("database")
                .kind(RuntimeComponentKind::Core)
                .shutdown("database_close", None, move || {
                    let shutdown_events = Arc::clone(&shutdown_events);
                    async move {
                        shutdown_events.lock().unwrap().push("database_shutdown");
                        Ok(())
                    }
                });
            registry
                .component("cache")
                .kind(RuntimeComponentKind::Core)
                .startup(
                    "cache_connect",
                    crate::StartupPhaseFailurePolicy::Required,
                    || async {
                        connect_test_resource()?;
                        Ok(())
                    },
                );
        })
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
        .component(crate::try_runtime_component_with_shutdown(|shutdown| {
            let component_token = shutdown.clone();
            Ok::<_, std::convert::Infallible>(RuntimeServiceComponent::new(
                "http",
                RuntimeComponentKind::Core,
                async move {
                    component_token.cancel();
                    Ok::<_, &'static str>(())
                },
                shutdown,
                || async {},
            ))
        }))
        .unwrap()
        // The registry hands every component the runtime's token (#608).
        .component(move |registry: &mut RuntimeComponentRegistry| {
            let shutdown = registry.shutdown_token();
            registry
                .component("observer")
                .kind(RuntimeComponentKind::Product)
                .shutdown("observe_shared_shutdown", None, move || {
                    let observed_component = Arc::clone(&observed_component);
                    let shutdown = shutdown.clone();
                    async move {
                        observed_component.store(shutdown.is_cancelled(), Ordering::SeqCst);
                        Ok(())
                    }
                });
        })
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
        .component(|registry: &mut RuntimeComponentRegistry| {
            registry.component("database").depends_on("missing");
        })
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
            .is_some_and(<dyn std::error::Error>::is::<crate::RuntimeComponentGraphError>)
    );
}

#[tokio::test]
async fn aster_runtime_shutdown_error_names_first_failed_phase_and_keeps_its_source() {
    let result = AsterRuntime::builder()
        .component(test_service())
        .component(|registry: &mut RuntimeComponentRegistry| {
            registry
                .component("cache")
                .kind(RuntimeComponentKind::Cache)
                .shutdown("cache_close", None, || async {
                    connect_test_resource()?;
                    Ok(())
                });
            registry
                .component("database")
                .kind(RuntimeComponentKind::Database)
                .shutdown("database_close", None, || async {
                    Err("close failed".into())
                });
        })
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
        .component(|registry: &mut RuntimeComponentRegistry| {
            registry
                .component("cache")
                .kind(RuntimeComponentKind::Cache)
                .shutdown(
                    "cache_close",
                    Some(Duration::from_millis(1)),
                    std::future::pending,
                );
        })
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
    let registry = {
        let mut registry = RuntimeComponentRegistry::new();
        registry.register_bundle(|registry: &mut RuntimeComponentRegistry| {
            registry.register_bundle(crate::ShutdownResourceComponent::new(
                "mail_outbox",
                RuntimeComponentKind::Mail,
                "mail_outbox_drain",
                &["background_tasks"],
                42_u8,
                |_| async { Ok(()) },
            ));
        });
        registry
    };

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
    super::RuntimeSignalTask::new(task, Arc::new(crate::takeover::TakeoverGate::new()))
        .cancel_and_join()
        .await;
}

#[tokio::test]
async fn a_raced_signal_finishes_the_stop_hook_decision_before_the_handler_joins() {
    let gate = Arc::new(crate::takeover::TakeoverGate::new());
    gate.note_signal();
    // The runtime has not claimed an abort: the handler is the one waiting on the decision.
    let hook_ran = Arc::new(AtomicBool::new(false));
    let task = tokio::spawn({
        let gate = Arc::clone(&gate);
        let hook_ran = Arc::clone(&hook_ran);
        async move {
            if gate.decide().await {
                hook_ran.store(true, Ordering::SeqCst);
            }
        }
    });
    // Let the handler park on the undecided gate before the runtime decides it.
    tokio::task::yield_now().await;
    gate.mark_taken_over();
    super::RuntimeSignalTask::new(task, gate)
        .cancel_and_join()
        .await;
    assert!(
        hook_ran.load(Ordering::SeqCst),
        "a signal racing the takeover must run the stop hook before the handler is joined"
    );
}

/// An environment that refuses signal handlers fails the run with `SignalInstall` before
/// startup, instead of exiting gracefully with status 0 the first time it is asked to stop.
#[tokio::test]
async fn a_signal_install_failure_fails_the_runtime_before_startup() {
    let mut runtime = AsterRuntime::builder()
        .component(RuntimeServiceComponent::new(
            "http",
            RuntimeComponentKind::Core,
            async { Ok::<_, &'static str>(()) },
            CancellationToken::default(),
            || async {},
        ))
        .build()
        .expect("the runtime should assemble");
    runtime.install_signals = || {
        Err(crate::shutdown::RuntimeSignalError::Install(
            std::io::Error::from(std::io::ErrorKind::PermissionDenied),
        ))
    };

    let error = runtime.run().await.expect_err("the run should fail");
    assert!(
        matches!(error, AsterRuntimeError::SignalInstall { .. }),
        "{error:?}"
    );
    assert_eq!(
        error.to_string(),
        "runtime could not install the termination signal listeners"
    );
    let source = error
        .source()
        .expect("the typed install error is the source");
    assert!(
        source
            .downcast_ref::<crate::shutdown::RuntimeSignalError>()
            .is_some()
    );
}

mod shutdown_contracts;

/// Registers the cancellation probe: "first" completes its startup (recording
/// `first_started`) and registers its cleanup (recording `first_shutdown`), while "second"
/// starts its startup phase (recording `second_started`) and hangs forever.
fn hang_in_second_startup_phase(
    events: &Arc<std::sync::Mutex<Vec<&'static str>>>,
) -> impl FnOnce(&mut RuntimeComponentRegistry) + use<> {
    let started = Arc::clone(events);
    let closed = Arc::clone(events);
    let second_started = Arc::clone(events);
    move |registry: &mut RuntimeComponentRegistry| {
        registry
            .component("first")
            .kind(RuntimeComponentKind::Core)
            .startup(
                "first_connect",
                crate::StartupPhaseFailurePolicy::Required,
                move || {
                    let started = Arc::clone(&started);
                    async move {
                        started.lock().unwrap().push("first_started");
                        Ok::<(), crate::PhaseError>(())
                    }
                },
            )
            .shutdown("first_close", None, move || {
                let closed = Arc::clone(&closed);
                async move {
                    closed.lock().unwrap().push("first_shutdown");
                    Ok(())
                }
            });
        registry
            .component("second")
            .kind(RuntimeComponentKind::Core)
            .startup(
                "second_connect",
                crate::StartupPhaseFailurePolicy::Required,
                move || {
                    let second_started = Arc::clone(&second_started);
                    async move {
                        second_started.lock().unwrap().push("second_started");
                        std::future::pending::<Result<(), crate::PhaseError>>().await
                    }
                },
            );
    }
}

#[tokio::test]
async fn startup_cancellation_returns_startupcancelled_and_cleans_up_completed_phases() {
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    // The coordinator checkpoints on the runtime-owned shutdown token, so the test cancels
    // the builder's token — the same token a signal handler would cancel.
    let builder = AsterRuntime::builder();
    let cancel_for_test = builder.shutdown_token().clone();

    let run_worker = tokio::spawn({
        let before_events = Arc::clone(&events);
        let probe = hang_in_second_startup_phase(&events);
        async move {
            builder
                .component(RuntimeServiceComponent::new(
                    "http",
                    RuntimeComponentKind::Core,
                    std::future::pending::<()>(),
                    CancellationToken::default(),
                    || async {},
                ))
                .before_shutdown(move || {
                    let before_events = Arc::clone(&before_events);
                    async move {
                        before_events.lock().unwrap().push("before_shutdown");
                    }
                })
                .component(probe)
                .run()
                .await
        }
    });

    timeout(Duration::from_secs(1), async {
        while !events.lock().unwrap().contains(&"second_started") {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the second startup phase should start before the cancellation");

    cancel_for_test.cancel();

    let outcome = timeout(Duration::from_secs(1), run_worker)
        .await
        .expect("the runtime should finish after the cancellation")
        .expect("the worker join should succeed");
    let Err(error) = outcome else {
        panic!("a cancelled startup must return an error");
    };
    let crate::AsterRuntimeError::StartupCancelled {
        startup_report,
        shutdown_report,
    } = error
    else {
        panic!("the error must be StartupCancelled, got {error}");
    };
    assert!(
        startup_report
            .phases
            .iter()
            .any(|phase| phase.name == "first_connect"),
        "the completed phase stays in the startup report"
    );
    assert!(
        !startup_report
            .phases
            .iter()
            .any(|phase| phase.name == "second_connect"),
        "the interrupted phase never ran"
    );
    assert!(
        shutdown_report
            .phases
            .iter()
            .any(|phase| phase.name == "first_close"),
        "the completed component was cleaned up"
    );
    assert_eq!(
        events.lock().unwrap().as_slice(),
        ["first_started", "second_started", "first_shutdown"],
        "the completed phase was cleaned up; the product stop hook and the hung phase never ran"
    );
}

#[tokio::test]
async fn a_pre_cancelled_token_cancels_startup_before_any_phase_runs() {
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    // Pre-cancel the runtime-owned shutdown token (the one the coordinator checkpoints on),
    // not the service token.
    let builder = AsterRuntime::builder();
    builder.shutdown_token().cancel();

    let outcome = builder
        .component(RuntimeServiceComponent::new(
            "http",
            RuntimeComponentKind::Core,
            std::future::pending::<()>(),
            CancellationToken::default(),
            || async {},
        ))
        .component(hang_in_second_startup_phase(&events))
        .component({
            let events = Arc::clone(&events);
            move |registry: &mut RuntimeComponentRegistry| {
                registry
                    .component("database")
                    .shutdown("database_close", None, move || {
                        let events = Arc::clone(&events);
                        async move {
                            events.lock().unwrap().push("database_shutdown");
                            Ok(())
                        }
                    });
            }
        })
        .run()
        .await;

    let Err(error) = outcome else {
        panic!("a pre-cancelled token must cancel startup");
    };
    let crate::AsterRuntimeError::StartupCancelled { startup_report, .. } = error else {
        panic!("the error must be StartupCancelled, got {error}");
    };
    assert!(
        startup_report.phases.is_empty(),
        "no phase runs when the token is cancelled before startup"
    );
    // A component whose startup phases never began is not shut down: "first" registered a
    // startup phase that never ran, so "first_close" is skipped. A component without startup
    // phases owns its resources from registration and always shuts down.
    assert_eq!(
        events.lock().unwrap().as_slice(),
        ["database_shutdown"],
        "only the component without startup phases is shut down"
    );
}
