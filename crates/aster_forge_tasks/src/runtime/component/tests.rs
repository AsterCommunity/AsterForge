#![expect(
    clippy::indexing_slicing,
    clippy::let_underscore_must_use,
    reason = "test code: a panic fails the test"
)]
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aster_forge_runtime::{
    AsterRuntime, AsterRuntimeError, RuntimeComponentKind, RuntimeComponentRegistry,
    RuntimeServiceComponent, StartupPhaseFailurePolicy,
};
use tokio::sync::{Semaphore, oneshot};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::{BACKGROUND_TASKS_SHUTDOWN_PHASE, BackgroundTaskComponent};
use crate::{
    BACKGROUND_TASKS_COMPONENT, BackgroundTasks, TaskConsumer, TaskConsumerConfig,
    TaskDispatchOutcome, TaskWakeup,
};

/// An injected store failure (never returned by these tests' consumers).
#[derive(Debug, thiserror::Error)]
#[error("probe failure")]
struct ProbeFailure;

/// A consumer over an in-memory queue that records what it did, and whose executions wait for
/// `gate`.
#[derive(Clone)]
struct Probe {
    name: &'static str,
    wakeup: TaskWakeup,
    queue: Arc<Mutex<Vec<u32>>>,
    claims: Arc<AtomicUsize>,
    gate: Arc<Semaphore>,
    events: Arc<Mutex<Vec<String>>>,
}

impl Probe {
    fn new(name: &'static str, events: &Arc<Mutex<Vec<String>>>, tasks: &[u32]) -> Self {
        Self {
            name,
            wakeup: TaskWakeup::default(),
            queue: Arc::new(Mutex::new(tasks.to_vec())),
            claims: Arc::default(),
            gate: Arc::new(Semaphore::new(0)),
            events: Arc::clone(events),
        }
    }

    fn record(&self, event: impl Into<String>) {
        self.events.lock().unwrap().push(event.into());
    }
}

impl TaskConsumer for Probe {
    type Task = u32;
    type Error = ProbeFailure;

    fn name(&self) -> &'static str {
        self.name
    }

    fn concurrency(&self) -> usize {
        1
    }

    fn poll_interval(&self) -> Duration {
        Duration::from_hours(1)
    }

    fn wakeup(&self) -> &TaskWakeup {
        &self.wakeup
    }

    fn claim(
        &self,
        available: usize,
    ) -> impl Future<Output = Result<Vec<u32>, ProbeFailure>> + Send {
        self.claims.fetch_add(1, Ordering::SeqCst);
        let mut queue = self.queue.lock().unwrap();
        let count = queue.len().min(available);
        std::future::ready(Ok(queue.drain(..count).collect()))
    }

    async fn execute(
        &self,
        task: u32,
        cancellation: CancellationToken,
    ) -> Result<TaskDispatchOutcome, ProbeFailure> {
        self.record(format!("{} started {task}", self.name));
        tokio::select! {
            permit = self.gate.acquire() => permit.unwrap().forget(),
            () = cancellation.cancelled() => {
                self.record(format!("{} cancelled {task}", self.name));
                return Ok(TaskDispatchOutcome::canceled());
            }
        }
        self.record(format!("{} finished {task}", self.name));
        Ok(TaskDispatchOutcome::succeeded())
    }

    fn release_unstarted(
        &self,
        task: u32,
    ) -> impl Future<Output = Result<(), ProbeFailure>> + Send {
        self.queue.lock().unwrap().push(task);
        std::future::ready(Ok(()))
    }
}

fn budget(drain: Duration) -> TaskConsumerConfig {
    TaskConsumerConfig {
        drain_timeout: drain,
        cancellation_timeout: Duration::from_secs(1),
    }
}

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting until {what}"));
}

/// A component that names `dependency` and records when its shutdown phase runs.
fn dependent(
    dependency: &'static str,
    events: &Arc<Mutex<Vec<String>>>,
) -> impl FnOnce(&mut RuntimeComponentRegistry) + Send + 'static {
    let events = Arc::clone(events);
    move |registry: &mut RuntimeComponentRegistry| {
        registry
            .component("dependent")
            .depends_on(dependency)
            .shutdown("dependent_shutdown", None, move || {
                events
                    .lock()
                    .unwrap()
                    .push("dependent shut down".to_owned());
                async { Ok(()) }
            });
    }
}

/// A running runtime with `components` and a service that ends when the sender is used (or
/// dropped): the one way components run (#608).
fn runtime(
    components: impl FnOnce(&mut RuntimeComponentRegistry) + Send + 'static,
) -> (
    oneshot::Sender<()>,
    JoinHandle<Result<(), AsterRuntimeError>>,
) {
    let (stop, stopped) = oneshot::channel::<()>();
    let run = AsterRuntime::builder()
        .component(RuntimeServiceComponent::new(
            "service",
            RuntimeComponentKind::Core,
            async move {
                let _ = stopped.await;
            },
            CancellationToken::new(),
            || async {},
        ))
        .component(components)
        .run();
    (stop, tokio::spawn(run))
}

/// A bare registry with `components` registered, for the component graph alone.
fn graph(components: impl FnOnce(&mut RuntimeComponentRegistry)) -> RuntimeComponentRegistry {
    let mut registry = RuntimeComponentRegistry::new();
    registry.register_bundle(components);
    registry
}

#[test]
fn the_component_registers_its_kind_and_shutdown_phase() {
    let registry = graph(|registry| {
        registry.register_bundle(BackgroundTaskComponent::new(BACKGROUND_TASKS_COMPONENT));
    });

    let descriptor = registry.descriptor(BACKGROUND_TASKS_COMPONENT).unwrap();
    assert_eq!(descriptor.kind, RuntimeComponentKind::Tasks);
    assert_eq!(
        descriptor
            .shutdown
            .iter()
            .map(|phase| phase.phase_name)
            .collect::<Vec<_>>(),
        [BACKGROUND_TASKS_SHUTDOWN_PHASE]
    );
    assert!(descriptor.startup.is_empty(), "{:?}", descriptor.startup);
}

/// Each group is its own component, under its own name.
#[test]
fn named_groups_are_components_of_their_own() {
    let registry = graph(|registry| {
        registry
            .register_bundle(BackgroundTaskComponent::new("consumer"))
            .register_bundle(BackgroundTaskComponent::new("scheduler"));
    });
    registry.validate().unwrap();
    assert!(registry.descriptor(BACKGROUND_TASKS_COMPONENT).is_none());
    for name in ["consumer", "scheduler"] {
        assert_eq!(
            registry.descriptor(name).unwrap().kind,
            RuntimeComponentKind::Tasks
        );
    }
}

/// #604: when the service stops, the consumer stops claiming at once, its running task finishes
/// and is joined, and only then does a component that depends on the group shut down.
#[tokio::test]
async fn shutdown_stops_claiming_joins_running_work_then_runs_dependents() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let probe = Probe::new("lane", &events, &[1]);
    let component = BackgroundTaskComponent::new("workers")
        .consumer(probe.clone(), budget(Duration::from_secs(5)));
    let [status] = <[_; 1]>::try_from(component.consumer_statuses())
        .ok()
        .unwrap();
    let dependent = dependent("workers", &events);
    let (stop, run) = runtime(move |registry| {
        registry
            .register_bundle(component)
            .register_bundle(dependent);
    });

    until("the task started", || {
        events
            .lock()
            .unwrap()
            .contains(&"lane started 1".to_owned())
    })
    .await;
    assert!(status.is_running());
    let claims_before_shutdown = probe.claims.load(Ordering::SeqCst);

    stop.send(()).unwrap();
    until("the consumer is draining", || !status.ready()).await;
    // Work enqueued while draining is not claimed, even when the consumer is woken.
    probe.queue.lock().unwrap().push(2);
    probe.wakeup.notify();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        *events.lock().unwrap(),
        ["lane started 1"],
        "the dependent waits for the running task"
    );
    probe.gate.add_permits(1);
    run.await.unwrap().unwrap();

    assert_eq!(
        *events.lock().unwrap(),
        ["lane started 1", "lane finished 1", "dependent shut down"]
    );
    assert_eq!(probe.claims.load(Ordering::SeqCst), claims_before_shutdown);
    assert_eq!(
        *probe.queue.lock().unwrap(),
        [2],
        "left for the next process"
    );
    assert!(!status.is_running());
}

/// A running task that outlives the drain budget is cancelled, and the group still joins it
/// before its dependents run.
#[tokio::test]
async fn a_task_past_the_drain_budget_is_cancelled_before_dependents_run() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let probe = Probe::new("lane", &events, &[1]);
    let component = BackgroundTaskComponent::new("workers")
        .consumer(probe.clone(), budget(Duration::from_millis(20)));
    let dependent = dependent("workers", &events);
    let (stop, run) = runtime(move |registry| {
        registry
            .register_bundle(component)
            .register_bundle(dependent);
    });
    until("the task started", || !events.lock().unwrap().is_empty()).await;

    stop.send(()).unwrap();
    run.await.unwrap().unwrap();
    assert_eq!(
        *events.lock().unwrap(),
        ["lane started 1", "lane cancelled 1", "dependent shut down"]
    );
}

/// Each consumer has its own runner and status, in the order they were added; every consumer of
/// the group is stopped and joined by the one shutdown phase.
#[tokio::test]
async fn every_consumer_runs_with_its_own_status() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let first = Probe::new("first", &events, &[1]);
    let second = Probe::new("second", &events, &[]);
    let component = BackgroundTaskComponent::new("workers")
        .consumer(first.clone(), budget(Duration::from_secs(5)))
        .consumer(second.clone(), budget(Duration::from_secs(5)));
    let statuses = component.consumer_statuses();
    assert_eq!(statuses.len(), 2);
    let (stop, run) = runtime(move |registry| {
        registry.register_bundle(component);
        assert_eq!(
            registry.descriptor("workers").unwrap().shutdown.len(),
            1,
            "one phase for the group"
        );
    });

    until("both consumers are ready", || {
        statuses.iter().all(crate::TaskRuntimeStatus::ready)
    })
    .await;
    until("the first consumer runs its task", || {
        statuses[0].active() == 1
    })
    .await;
    assert_eq!(statuses[1].active(), 0, "the second has nothing to run");
    first.gate.add_permits(1);
    until("the first task finished", || statuses[0].active() == 0).await;

    stop.send(()).unwrap();
    run.await.unwrap().unwrap();
    assert!(statuses.iter().all(|status| !status.is_running()));
}

/// A consumer whose shutdown budget is refused does not run, and the component's required
/// startup phase fails, so the runtime does not start and the component's other groups spawn
/// nothing.
#[tokio::test]
async fn a_refused_budget_fails_startup_and_never_runs_the_consumer() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let probe = Probe::new("lane", &events, &[1]);
    let group_spawned = Arc::new(AtomicBool::new(false));
    let spawned = Arc::clone(&group_spawned);
    let refused = TaskConsumerConfig {
        drain_timeout: Duration::from_hours(24),
        cancellation_timeout: Duration::from_secs(1),
    };
    let component = BackgroundTaskComponent::new("workers")
        .spawn(move |stop| {
            spawned.store(true, Ordering::SeqCst);
            BackgroundTasks::with_shutdown_token(stop)
        })
        .consumer(probe.clone(), refused);
    let status = component.consumer_statuses().remove(0);

    let (_stop, run) = runtime(move |registry| {
        registry.register_bundle(component);
    });
    let error = run.await.unwrap().unwrap_err();

    let AsterRuntimeError::Startup {
        phase,
        source,
        report,
        ..
    } = &error
    else {
        panic!("expected a startup failure, got {error:?}");
    };
    assert_eq!(*phase, "task_consumer_config");
    assert!(matches!(
        source.downcast_ref::<crate::TaskCoreError>(),
        Some(crate::TaskCoreError::ShutdownBudgetTooLong { max_hours: 24 })
    ));
    assert_eq!(report.phases.len(), 1);
    assert_eq!(probe.claims.load(Ordering::SeqCst), 0, "never claimed");
    assert!(!status.is_running());
    assert!(
        !group_spawned.load(Ordering::SeqCst),
        "no group of a refused component spawns"
    );
}

/// A refused component whose required phase never begins (startup cancelled by an earlier phase)
/// is skipped by shutdown (#937); none of its other groups may have spawned workers that are
/// still active while its dependents shut down.
#[tokio::test]
async fn a_refused_component_spawns_no_group_before_its_required_phase() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let group_spawned = Arc::new(AtomicBool::new(false));
    let spawned = Arc::clone(&group_spawned);
    let worker_events = Arc::clone(&events);
    let refused = TaskConsumerConfig {
        drain_timeout: Duration::from_hours(25),
        cancellation_timeout: Duration::ZERO,
    };
    let component = BackgroundTaskComponent::new("workers")
        .spawn(move |stop| {
            spawned.store(true, Ordering::SeqCst);
            worker_events
                .lock()
                .unwrap()
                .push("worker spawned".to_owned());
            BackgroundTasks::with_shutdown_token(stop)
        })
        .consumer(Probe::new("lane", &events, &[]), refused);
    let dependent = dependent("workers", &events);
    let (stop, run) = runtime(move |registry| {
        let shutdown = registry.shutdown_token();
        registry.component("blocker").startup(
            "blocker_start",
            StartupPhaseFailurePolicy::Required,
            move || {
                let shutdown = shutdown.clone();
                async move {
                    // A termination signal cancels the runtime's token mid-startup.
                    shutdown.cancel();
                    std::future::pending::<Result<(), aster_forge_runtime::PhaseError>>().await
                }
            },
        );
        registry
            .register_bundle(component)
            .register_bundle(dependent);
    });
    let error = run.await.unwrap().unwrap_err();
    assert!(
        matches!(error, AsterRuntimeError::StartupCancelled { .. }),
        "{error:?}"
    );
    assert!(
        !group_spawned.load(Ordering::SeqCst),
        "the refused component spawned a group"
    );
    assert_eq!(*events.lock().unwrap(), ["dependent shut down"]);
    drop(stop);
}

#[test]
fn a_refused_budget_registers_the_required_startup_phase_only_then() {
    let registry = graph(|registry| {
        let events = Arc::new(Mutex::new(Vec::new()));
        registry.register_bundle(BackgroundTaskComponent::new("refused").consumer(
            Probe::new("lane", &events, &[]),
            TaskConsumerConfig {
                drain_timeout: Duration::from_hours(25),
                cancellation_timeout: Duration::ZERO,
            },
        ));
    });
    let startup = &registry.descriptor("refused").unwrap().startup;
    assert_eq!(startup.len(), 1);
    assert_eq!(startup[0].phase_name, "task_consumer_config");
    assert_eq!(
        startup[0].failure_policy,
        StartupPhaseFailurePolicy::Required
    );
}

/// A consumer added to a runtime stops claiming when the service stops, before any shutdown
/// phase runs: the group took the runtime's shutdown token from the registry, the only way it is
/// added (#608). A phase the group waits for sees the consumer draining already.
#[tokio::test]
async fn a_runtime_consumer_stops_claiming_on_the_service_stop() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let probe = Probe::new("lane", &events, &[]);
    let component = BackgroundTaskComponent::new("workers")
        .consumer(probe.clone(), budget(Duration::from_secs(5)));
    let status = component.consumer_statuses().remove(0);
    let observed = status.clone();
    let draining_before_phases = Arc::new(AtomicBool::new(false));
    let record = Arc::clone(&draining_before_phases);
    let (stop, run) = runtime(move |registry| {
        registry.register_bundle(component);
        // Shuts down before the group: the consumer must already be draining here.
        registry
            .component("earlier")
            .shutdown("earlier_shutdown", None, move || {
                let (status, record) = (observed.clone(), Arc::clone(&record));
                async move {
                    let drained = tokio::time::timeout(Duration::from_secs(2), async {
                        while status.ready() {
                            tokio::time::sleep(Duration::from_millis(1)).await;
                        }
                    })
                    .await
                    .is_ok();
                    record.store(drained, Ordering::SeqCst);
                    Ok(())
                }
            });
        registry.component("workers").depends_on("earlier");
    });
    until("the consumer is ready", || status.ready()).await;

    stop.send(()).unwrap();
    run.await.unwrap().unwrap();
    assert!(
        draining_before_phases.load(Ordering::SeqCst),
        "the service's stop reached the consumer before the shutdown phases"
    );
    assert!(!status.is_running());
}

#[tokio::test]
async fn process_maintenance_stops_after_the_main_service_instead_of_on_signal() {
    for after_service in [false, true] {
        let captured = Arc::new(Mutex::new(None));
        let capture = Arc::clone(&captured);
        // Records whether the group's token was cancelled when its shutdown phase began.
        let at_phase = Arc::new(Mutex::new(None));
        let (observed, record) = (Arc::clone(&captured), Arc::clone(&at_phase));
        let component = BackgroundTaskComponent::new("maintenance").spawn(move |stop| {
            *capture.lock().unwrap() = Some(stop.clone());
            BackgroundTasks::with_shutdown_token(stop)
        });
        let component = if after_service {
            component.after_service()
        } else {
            component
        };
        let (stop, run) = runtime(move |registry| {
            registry.register_bundle(component);
            registry
                .component("observer")
                .shutdown("observe", None, move || {
                    let token = observed.lock().unwrap().clone().unwrap();
                    *record.lock().unwrap() = Some(token.is_cancelled());
                    async { Ok(()) }
                });
            registry.component("maintenance").depends_on("observer");
        });
        stop.send(()).unwrap();
        run.await.unwrap().unwrap();
        assert_eq!(*at_phase.lock().unwrap(), Some(!after_service));
        let token = captured.lock().unwrap().clone().unwrap();
        assert!(token.is_cancelled(), "the shutdown phase stops it");
    }
}

#[tokio::test]
async fn spawned_workers_stop_on_the_runtime_shutdown_token_and_are_joined() {
    let stopped = Arc::new(AtomicBool::new(false));
    let observed = Arc::clone(&stopped);
    let component = BackgroundTaskComponent::new(BACKGROUND_TASKS_COMPONENT).spawn(move |stop| {
        let mut tasks = BackgroundTasks::with_shutdown_token(stop.clone());
        tasks.push(async move {
            stop.cancelled().await;
            observed.store(true, Ordering::SeqCst);
        });
        tasks
    });
    let (stop, run) = runtime(move |registry| {
        registry.register_bundle(component);
    });
    stop.send(()).unwrap();
    run.await.unwrap().unwrap();
    assert!(stopped.load(Ordering::SeqCst));
}

/// One group may run product workers and consumers together; the shutdown phase joins both.
#[tokio::test]
async fn one_group_joins_spawned_workers_and_consumers_together() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let probe = Probe::new("lane", &events, &[]);
    let worker_events = Arc::clone(&events);
    let component = BackgroundTaskComponent::new("workers")
        .spawn(move |stop| {
            let mut tasks = BackgroundTasks::with_shutdown_token(stop.clone());
            tasks.push(async move {
                stop.cancelled().await;
                worker_events
                    .lock()
                    .unwrap()
                    .push("worker stopped".to_owned());
            });
            tasks
        })
        .consumer(probe, budget(Duration::from_secs(5)));
    let status = component.consumer_statuses().remove(0);
    let dependent = dependent("workers", &events);
    let (stop, run) = runtime(move |registry| {
        registry
            .register_bundle(component)
            .register_bundle(dependent);
    });
    until("the consumer is ready", || status.ready()).await;

    stop.send(()).unwrap();
    run.await.unwrap().unwrap();
    assert_eq!(
        *events.lock().unwrap(),
        ["worker stopped", "dependent shut down"]
    );
    assert!(!status.is_running());
}
