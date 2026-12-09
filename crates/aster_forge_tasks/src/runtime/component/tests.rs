use aster_forge_runtime::{RuntimeComponentBundle, RuntimeComponentKind};
use tokio_util::sync::CancellationToken;

use super::{
    BACKGROUND_TASKS_COMPONENT, BACKGROUND_TASKS_SHUTDOWN_PHASE,
    background_task_component_from_shutdown, background_task_component_with_definitions,
};
use crate::{BackgroundTasks, RuntimeTaskDefinition};

const TEST_DEFINITIONS: &[RuntimeTaskDefinition<TestRuntimeTask, TestPresentationCode>] = &[
    RuntimeTaskDefinition {
        kind: TestRuntimeTask::Cleanup,
        wire_value: "cleanup",
        display_name: "Cleanup",
        presentation_code: TestPresentationCode::Cleanup,
    },
    RuntimeTaskDefinition {
        kind: TestRuntimeTask::Dispatch,
        wire_value: "dispatch",
        display_name: "Dispatch",
        presentation_code: TestPresentationCode::Dispatch,
    },
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TestRuntimeTask {
    Cleanup,
    Dispatch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TestPresentationCode {
    Cleanup,
    Dispatch,
}

#[test]
fn background_task_component_registers_definitions_and_shutdown() {
    let registry = aster_forge_runtime::RuntimeComponentRegistry::configured(|registry| {
        background_task_component_with_definitions(BackgroundTasks::new(), TEST_DEFINITIONS)
            .register(registry);
    });

    let descriptor = registry
        .descriptor(BACKGROUND_TASKS_COMPONENT)
        .expect("background task component should be registered");
    assert_eq!(descriptor.kind, RuntimeComponentKind::Tasks);
    assert_eq!(
        descriptor
            .shutdown
            .first()
            .expect("background task shutdown should be registered")
            .phase_name,
        BACKGROUND_TASKS_SHUTDOWN_PHASE
    );
    assert_eq!(
        descriptor
            .tasks
            .iter()
            .map(|task| (task.task_name, task.display_name))
            .collect::<Vec<_>>(),
        vec![("cleanup", "Cleanup"), ("dispatch", "Dispatch")]
    );
}

#[tokio::test]
async fn named_groups_register_only_their_own_definitions_and_shutdown_resources() {
    let mut registry = aster_forge_runtime::RuntimeComponentRegistry::new();
    super::BackgroundTaskRuntimeDefinitionsComponent::new(BackgroundTasks::new(), TEST_DEFINITIONS)
        .named("consumer")
        .with_definition_filter(|kind| *kind == TestRuntimeTask::Dispatch)
        .register(&mut registry);
    super::BackgroundTaskRuntimeDefinitionsComponent::new(BackgroundTasks::new(), TEST_DEFINITIONS)
        .named("scheduler")
        .with_definition_filter(|kind| *kind == TestRuntimeTask::Cleanup)
        .register(&mut registry);
    registry.validate().unwrap();
    assert!(registry.descriptor(BACKGROUND_TASKS_COMPONENT).is_none());
    assert_eq!(
        registry.descriptor("consumer").unwrap().tasks[0].task_name,
        "dispatch"
    );
    assert_eq!(
        registry.descriptor("scheduler").unwrap().tasks[0].task_name,
        "cleanup"
    );
    assert!(!registry.shutdown().await.has_failures());
}

#[tokio::test]
async fn process_maintenance_stops_after_the_main_service_instead_of_on_signal() {
    let captured = std::sync::Arc::new(std::sync::Mutex::new(None));
    let capture = captured.clone();
    let builder = aster_forge_runtime::AsterRuntime::builder();
    let signal = builder.shutdown_token().clone();
    let builder = builder.component(
        super::background_task_component_with_definitions_from_shutdown(
            TEST_DEFINITIONS,
            move |stop: CancellationToken| {
                *capture.lock().unwrap() = Some(stop.clone());
                BackgroundTasks::with_shutdown_token(stop)
            },
        )
        .after_service(),
    );
    signal.cancel();
    assert!(!captured.lock().unwrap().as_ref().unwrap().is_cancelled());
    builder
        .component(aster_forge_runtime::RuntimeServiceComponent::new(
            "test_service",
            RuntimeComponentKind::Core,
            async {},
            CancellationToken::new(),
            || async {},
        ))
        .run()
        .await
        .unwrap();
    assert!(captured.lock().unwrap().as_ref().unwrap().is_cancelled());
}

#[tokio::test]
async fn background_task_component_from_shutdown_uses_runtime_shutdown_token() {
    let observed = std::sync::Arc::new(std::sync::Mutex::new(false));
    let observed_spawn = observed.clone();
    let runtime = aster_forge_runtime::AsterRuntime::builder()
        .component(aster_forge_runtime::RuntimeServiceComponent::new(
            "test_service",
            RuntimeComponentKind::Core,
            async {},
            CancellationToken::default(),
            || async {},
        ))
        .component(background_task_component_from_shutdown(move |shutdown| {
            let mut tasks = BackgroundTasks::with_shutdown_token(shutdown.clone());
            let observed_task = observed_spawn.clone();
            tasks.push(async move {
                shutdown.cancelled().await;
                match observed_task.lock() {
                    Ok(mut value) => *value = true,
                    Err(poisoned) => *poisoned.into_inner() = true,
                }
            });
            tasks
        }))
        .build()
        .expect("runtime should build with spawned background task component");

    runtime
        .run()
        .await
        .expect("runtime should shut down cleanly");
    assert!(
        *observed
            .lock()
            .expect("observed mutex should not be poisoned")
    );
}
#[tokio::test]
async fn named_factories_isolate_signal_and_process_maintenance_tokens() {
    for after_service in [false, true] {
        let observed = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let capture = observed.clone();
        let builder = aster_forge_runtime::AsterRuntime::builder();
        let signal = builder.shutdown_token().clone();
        let component = super::background_task_component_from_shutdown(move |stop| {
            capture.lock().unwrap().push(stop.clone());
            BackgroundTasks::with_shutdown_token(stop)
        })
        .named("local_maintenance");
        let builder = if after_service {
            builder.component(component.after_service())
        } else {
            builder.component(component)
        };
        let capture = observed.clone();
        let builder = builder.component(
            super::background_task_component_with_definitions_from_shutdown(
                TEST_DEFINITIONS,
                move |stop| {
                    capture.lock().unwrap().push(stop.clone());
                    BackgroundTasks::with_shutdown_token(stop)
                },
            )
            .named("task_consumers")
            .with_definition_filter(|kind| *kind == TestRuntimeTask::Dispatch),
        );
        signal.cancel();
        {
            let tokens = observed.lock().unwrap();
            assert_eq!(tokens[0].is_cancelled(), !after_service);
            assert!(tokens[1].is_cancelled());
        }
        let metadata_seen = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let checked = metadata_seen.clone();
        let builder = builder.component(aster_forge_runtime::runtime_component(
            move |registry: &mut aster_forge_runtime::RuntimeComponentRegistry| {
                assert!(registry.descriptor(BACKGROUND_TASKS_COMPONENT).is_none());
                assert_eq!(
                    registry.descriptor("task_consumers").unwrap().tasks.len(),
                    1
                );
                assert_eq!(
                    registry.descriptor("task_consumers").unwrap().tasks[0].task_name,
                    "dispatch"
                );
                assert_eq!(
                    registry.descriptor("local_maintenance").unwrap().tasks,
                    Vec::<aster_forge_runtime::RuntimeTaskDescriptor>::new()
                );
                checked.store(true, std::sync::atomic::Ordering::SeqCst);
            },
        ));
        builder
            .component(aster_forge_runtime::RuntimeServiceComponent::new(
                "test_service",
                RuntimeComponentKind::Core,
                async {},
                CancellationToken::new(),
                || async {},
            ))
            .run()
            .await
            .unwrap();
        assert!(metadata_seen.load(std::sync::atomic::Ordering::SeqCst));
        assert!(
            observed
                .lock()
                .unwrap()
                .iter()
                .all(CancellationToken::is_cancelled)
        );
    }
}
