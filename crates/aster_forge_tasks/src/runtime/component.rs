//! The background-task runtime component (#604, #607).
//!
//! Products decide which workers run in a group and which task descriptors they show operators.
//! Forge owns the rest: spawning each group from the runtime's shutdown token, running every
//! [`TaskConsumer`] with its own runner and [`TaskRuntimeStatus`], registering the group's static
//! task metadata, and stopping and joining every worker exactly once, in the group's place in the
//! runtime's shutdown graph.

use std::time::Duration;

use aster_forge_logging::Instrument as _;
use aster_forge_runtime::{
    AsterRuntimeBuilder, AsterRuntimeComponent, PhaseError, RuntimeComponentBundle,
    RuntimeComponentKind, RuntimeComponentRegistry, RuntimeTaskDescriptor,
    StartupPhaseFailurePolicy,
};
use tokio_util::sync::CancellationToken;

use crate::queue::consumer::run_task_consumer;
use crate::{
    BackgroundTasks, RuntimeTaskDefinition, TaskConsumer, TaskConsumerConfig, TaskCoreError,
    TaskRuntimeStatus,
};

/// Stable shutdown phase name for background task workers.
pub const BACKGROUND_TASKS_SHUTDOWN_PHASE: &str = "background_tasks";

/// Startup phase that refuses to start a runtime with a consumer whose shutdown budget is
/// invalid. Registered only by a component holding such a consumer.
const TASK_CONSUMER_CONFIG_STARTUP_PHASE: &str = "task_consumer_config";

/// How long a consumer group's join waits past the consumer's own shutdown budget
/// (`drain_timeout + cancellation_timeout`): the runner aborts and joins its leftover work at
/// that budget, so this covers only that final join.
const CONSUMER_JOIN_MARGIN: Duration = Duration::from_secs(5);

/// One group's workers, made from the stop token when the component is registered.
///
/// Boxed: one component holds groups of different closure and consumer types, chained in any
/// number, and each is called once.
type SpawnGroup = Box<dyn FnOnce(CancellationToken) -> BackgroundTasks + Send>;

/// A group of background workers as one runtime component (#604, #607).
///
/// Build it with [`new`](Self::new) and chain what the group runs:
///
/// - [`spawn`](Self::spawn): product workers, spawned from the group's stop token;
/// - [`consumer`](Self::consumer): a [`TaskConsumer`], run by Forge's runner;
/// - [`definitions`](Self::definitions): the static task descriptors the group shows operators;
/// - [`after_service`](Self::after_service): keep the workers running until the group's
///   shutdown phase instead of stopping them when the service stops.
///
/// Then register it with `AsterRuntime::builder().component(..)`, or with
/// `RuntimeComponentRegistry::register_bundle` in a test of the component graph. Its workers start
/// when it is added.
///
/// Shutdown: the group's stop token is the runtime's shutdown token, cancelled when the service
/// stops (with [`after_service`](Self::after_service), a token of its own, cancelled in the
/// group's shutdown phase). A consumer stops claiming at once, lets its running tasks finish
/// within `drain_timeout`, then cancels them and waits `cancellation_timeout` more. The group's
/// shutdown phase, [`BACKGROUND_TASKS_SHUTDOWN_PHASE`], cancels the token and joins every worker,
/// so a component that names this group as a dependency shuts down only after every claim has
/// stopped and every running task has ended.
///
/// ```
/// use aster_forge_tasks::{BackgroundTaskComponent, BackgroundTasks};
///
/// let maintenance = BackgroundTaskComponent::new("maintenance")
///     .spawn(|stop| {
///         let mut tasks = BackgroundTasks::with_shutdown_token(stop.clone());
///         tasks.push(async move { stop.cancelled().await });
///         tasks
///     })
///     .after_service();
/// # drop(maintenance);
/// ```
#[must_use = "a component does nothing until it is registered"]
pub struct BackgroundTaskComponent {
    name: &'static str,
    stop_on_signal: bool,
    tasks: Vec<RuntimeTaskDescriptor>,
    groups: Vec<SpawnGroup>,
    statuses: Vec<TaskRuntimeStatus>,
    refused: Option<TaskCoreError>,
}

impl BackgroundTaskComponent {
    /// An empty group registered as the runtime component `name`
    /// ([`BACKGROUND_TASKS_COMPONENT`](crate::BACKGROUND_TASKS_COMPONENT) for a product's main group). Each group needs its own
    /// name: it is the group's identity in the shutdown graph.
    pub const fn new(name: &'static str) -> Self {
        Self {
            name,
            stop_on_signal: true,
            tasks: Vec::new(),
            groups: Vec::new(),
            statuses: Vec::new(),
            refused: None,
        }
    }

    /// Adds product workers: `spawn` receives the group's stop token and returns the spawned
    /// workers, with the shutdown grace their own shutdown needs
    /// ([`BackgroundTasks::with_shutdown_grace`]).
    pub fn spawn<F>(mut self, spawn: F) -> Self
    where
        F: FnOnce(CancellationToken) -> BackgroundTasks + Send + 'static,
    {
        self.groups.push(Box::new(spawn));
        self
    }

    /// Adds a consumer, run by Forge's runner with `config`'s shutdown budget. The runner owns a
    /// new [`TaskRuntimeStatus`], which [`consumer_statuses`](Self::consumer_statuses) returns.
    ///
    /// A `config` whose budget is over 24 hours is refused: the consumer does not run, and the
    /// component's required startup phase `task_consumer_config` fails, so the runtime does
    /// not start.
    ///
    /// Not for the mail outbox: `aster_forge_mail::MailOutboxConsumer` gets a runtime component
    /// of its own, `MAIL_OUTBOX_COMPONENT` (#605), which runs it, stops its claiming and then
    /// drains it, so the audit shutdown record that waits for that component waits for the
    /// mail too. The shutdown order between components follows their names: a component waits
    /// only for the groups it names as dependencies.
    pub fn consumer<C: TaskConsumer>(mut self, consumer: C, config: TaskConsumerConfig) -> Self {
        let status = TaskRuntimeStatus::new();
        self.statuses.push(status.clone());
        if let Err(error) = config.validate() {
            self.refused.get_or_insert(error);
            return self;
        }
        let grace = config
            .drain_timeout
            .saturating_add(config.cancellation_timeout)
            .saturating_add(CONSUMER_JOIN_MARGIN);
        self.groups.push(Box::new(move |stop: CancellationToken| {
            let mut tasks = BackgroundTasks::with_shutdown_token_and_grace(stop.clone(), grace);
            // The runner logs to the dispatcher the component was added under.
            tasks.push(
                async move {
                    let consumer_name = consumer.name();
                    if let Err(error) = run_task_consumer(consumer, stop, config, status).await {
                        // Unreachable: the budget was checked above. Logged rather than dropped.
                        aster_forge_logging::error!(
                            consumer = consumer_name,
                            error = &error as &dyn std::error::Error,
                            "task consumer refused to start"
                        );
                    }
                }
                .with_current_dispatch(),
            );
            tasks
        }));
        self
    }

    /// Registers the static descriptors of the tasks this group runs, for example a catalog
    /// generated by [`crate::runtime_task_registry!`] or the part of it this group mounts:
    /// `.definitions(TASKS.iter().filter(|task| task.kind == Kind::Cleanup))`.
    pub fn definitions<Kind, PresentationCode>(
        mut self,
        definitions: impl IntoIterator<Item = &'static RuntimeTaskDefinition<Kind, PresentationCode>>,
    ) -> Self
    where
        Kind: 'static,
        PresentationCode: 'static,
    {
        self.tasks
            .extend(definitions.into_iter().map(|task| RuntimeTaskDescriptor {
                task_name: task.wire_value,
                display_name: task.display_name,
            }));
        self
    }

    /// Keeps the workers running after the service stops, until the group's own shutdown phase:
    /// for process-owned maintenance that the service and its producers rely on while they stop.
    pub const fn after_service(mut self) -> Self {
        self.stop_on_signal = false;
        self
    }

    /// The status of each consumer, in the order they were added, for the product's role
    /// health. Every clone reads its consumer's runner.
    #[must_use]
    pub fn consumer_statuses(&self) -> Vec<TaskRuntimeStatus> {
        self.statuses.clone()
    }

    /// Spawns every group from `stop`: what the registry then owns.
    fn spawn_with(self, stop: &CancellationToken) -> SpawnedComponent {
        let Self {
            name,
            tasks,
            groups,
            refused,
            ..
        } = self;
        SpawnedComponent {
            name,
            tasks,
            groups: groups
                .into_iter()
                .map(|spawn| spawn(stop.clone()))
                .collect(),
            refused,
        }
    }
}

/// A [`BackgroundTaskComponent`] whose workers run, ready to register.
struct SpawnedComponent {
    name: &'static str,
    tasks: Vec<RuntimeTaskDescriptor>,
    groups: Vec<BackgroundTasks>,
    refused: Option<TaskCoreError>,
}

impl RuntimeComponentBundle for SpawnedComponent {
    fn register(self, registry: &mut RuntimeComponentRegistry) {
        let Self {
            name,
            tasks,
            groups,
            refused,
        } = self;
        let mut component = registry.component(name);
        component.kind(RuntimeComponentKind::Tasks);
        for task in tasks {
            component.task(task.task_name, task.display_name);
        }
        if let Some(refused) = refused {
            let mut refused = Some(refused);
            component.startup(
                TASK_CONSUMER_CONFIG_STARTUP_PHASE,
                StartupPhaseFailurePolicy::Required,
                move || {
                    let refused = refused.take();
                    async move { refused.map_or(Ok(()), |error| Err(PhaseError::from(error))) }
                },
            );
        }
        component.shutdown_once(
            BACKGROUND_TASKS_SHUTDOWN_PHASE,
            None,
            groups,
            |groups| async move {
                futures::future::join_all(groups.into_iter().map(BackgroundTasks::shutdown)).await;
                Ok(())
            },
        );
    }
}

/// Registered on a runtime builder, the group stops with the runtime's shutdown token, unless it
/// runs [`after_service`](BackgroundTaskComponent::after_service).
impl<S> AsterRuntimeComponent<S> for BackgroundTaskComponent {
    type Output = AsterRuntimeBuilder<S>;

    fn apply(self, builder: AsterRuntimeBuilder<S>) -> Self::Output {
        let stop = if self.stop_on_signal {
            builder.shutdown_token().clone()
        } else {
            CancellationToken::new()
        };
        builder.component(aster_forge_runtime::runtime_component(
            self.spawn_with(&stop),
        ))
    }
}

/// Registered on a bare registry (a test of the component graph), there is no service: the group
/// stops in its shutdown phase.
impl RuntimeComponentBundle for BackgroundTaskComponent {
    fn register(self, registry: &mut RuntimeComponentRegistry) {
        self.spawn_with(&CancellationToken::new())
            .register(registry);
    }
}

#[cfg(test)]
mod tests;
