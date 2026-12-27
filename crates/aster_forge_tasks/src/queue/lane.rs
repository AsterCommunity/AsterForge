//! The queue's consumers (#695): one per lane, run by Forge's consumer runner, each claiming its
//! lane's tasks and running them through their kinds' handlers, and one that finishes requested
//! cancellations outside every lane's quota.

use std::collections::HashMap;
use std::future::Future;
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use self::attempt::{Ended, Execution};
use super::handle::TaskQueue;
use super::handler::TaskHandler;
use super::kind::{TaskKindName, TaskLaneName};
use super::metrics::{TaskMetric, TaskMetricsRecorder};
use super::store::TaskStoreError;
use super::store::apply::{Applied, TaskChange};
use super::store::claim::{ClaimOrigin, Claimed, LaneClaim};
#[cfg(feature = "test-support")]
use crate::DispatchStats;
use crate::{
    BackgroundTaskComponent, LeaseTtl, TaskConsumer, TaskConsumerConfig, TaskCoreError,
    TaskDispatchOutcome, TaskNotify, TaskWakeup,
};

mod attempt;

/// How many requested cancellations one process finishes at once: finishing one runs only the
/// kind's `on_finished_in`, so it takes no lane's quota.
const CANCELLATIONS_AT_ONCE: usize = 4;

/// A lane's worker limits, read before each claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LaneLimits {
    /// How many of the lane's tasks this process runs at once; zero pauses the lane here.
    pub local: u32,
    /// How many of the lane's tasks the whole cluster runs at once; `None` for no limit.
    pub cluster: Option<NonZeroU32>,
}

/// How often consumers poll, read before each claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PollIntervals {
    /// The poll interval while tasks keep coming.
    pub interval: Duration,
    /// The longest interval an idle consumer backs off to (at least `interval`).
    pub idle_max: Duration,
}

/// The product's live consumer settings: one implementation for every lane, read on each poll,
/// so a configuration reload applies at the next one (`AsterDrive` reads its runtime
/// configuration; a product with constant limits returns constants).
pub trait TaskLaneSettings: Send + Sync + 'static {
    /// The limits of `lane`.
    fn limits(&self, lane: TaskLaneName) -> LaneLimits;
    /// The poll intervals.
    fn poll(&self) -> PollIntervals;
}

/// How the queue's consumers run tasks.
#[derive(Debug, Clone)]
pub struct TaskRunConfig {
    /// The lease each claim takes and each heartbeat renews.
    pub lease_ttl: LeaseTtl,
    /// How often a running task's lease is renewed: at most half the lease.
    pub heartbeat: Duration,
    /// The directory under which each attempt gets its scratch directory
    /// ([`TaskContext::temp_dir`](crate::TaskContext::temp_dir)).
    pub temp_root: PathBuf,
    /// The shutdown budget of each consumer.
    pub shutdown: TaskConsumerConfig,
}

/// The queue's consumers, built lane by lane ([`TaskQueue::consumers`]).
pub struct TaskConsumers {
    queue: TaskQueue,
    config: TaskRunConfig,
    settings: Arc<dyn TaskLaneSettings>,
    lanes: Vec<TaskLaneName>,
    handlers: Vec<Arc<dyn LaneHandler>>,
    metrics: Option<Arc<dyn TaskMetricsRecorder>>,
}

impl std::fmt::Debug for TaskConsumers {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TaskConsumers")
            .field("lanes", &self.lanes)
            .finish_non_exhaustive()
    }
}

impl TaskQueue {
    /// The queue's consumers, running tasks as `config` says with `settings`' live limits: add
    /// each lane, then each kind's handler, then mount them on a runtime component.
    #[must_use]
    pub fn consumers(
        &self,
        config: TaskRunConfig,
        settings: impl TaskLaneSettings,
    ) -> TaskConsumers {
        TaskConsumers {
            queue: self.clone(),
            config,
            settings: Arc::new(settings),
            lanes: Vec::new(),
            handlers: Vec::new(),
            metrics: None,
        }
    }
}

/// The consumers [`TaskConsumers`] builds: one per lane, and the one finishing cancellations.
pub(crate) struct Built {
    pub(crate) lanes: Vec<LaneConsumer>,
    pub(crate) cancellations: CancellationConsumer,
    pub(crate) shutdown: TaskConsumerConfig,
}

impl TaskConsumers {
    /// Adds a lane: one consumer claims its tasks.
    #[must_use]
    pub fn lane(mut self, lane: TaskLaneName) -> Self {
        self.lanes.push(lane);
        self
    }

    /// Adds the handler of its kind, run on its lane.
    #[must_use]
    pub fn handler<H: TaskHandler>(mut self, handler: H) -> Self {
        self.handlers.push(Arc::new(Registered(handler)));
        self
    }

    /// Reports the consumers' measurements to `recorder`.
    #[must_use]
    pub fn metrics(mut self, recorder: Arc<dyn TaskMetricsRecorder>) -> Self {
        self.metrics = Some(recorder);
        self
    }

    /// Mounts one consumer per lane on `component`, and one that finishes requested
    /// cancellations of every kind outside the lanes' quotas (a paused or full lane does not
    /// keep a task `Canceling`).
    ///
    /// # Errors
    ///
    /// [`TaskCoreError::HeartbeatTooSlow`] for a heartbeat slower than half the lease,
    /// [`TaskCoreError::LaneUndeclared`] for a handler whose lane was not added,
    /// [`TaskCoreError::KindRegisteredTwice`], and [`TaskCoreError::LaneUnused`] for a lane no
    /// handler runs on. Refuse to start on any of them: each is a wiring mistake.
    pub fn component(
        self,
        mut component: BackgroundTaskComponent,
    ) -> Result<BackgroundTaskComponent, TaskCoreError> {
        let built = self.build()?;
        for consumer in built.lanes {
            component = component.consumer(consumer, built.shutdown);
        }
        Ok(component.consumer(built.cancellations, built.shutdown))
    }

    /// The consumers, checked as [`Self::component`] says.
    pub(crate) fn build(self) -> Result<Built, TaskCoreError> {
        let Self {
            queue,
            config,
            settings,
            lanes,
            handlers,
            metrics,
        } = self;
        let heartbeat = config.heartbeat;
        if heartbeat.is_zero()
            || heartbeat >= config.lease_ttl.renewal_timeout(heartbeat)
            || heartbeat.saturating_mul(2) > config.lease_ttl.as_duration()
        {
            return Err(TaskCoreError::HeartbeatTooSlow {
                heartbeat_interval_ms: u64::try_from(heartbeat.as_millis()).unwrap_or(u64::MAX),
                lease_ttl_secs: config.lease_ttl.as_duration().as_secs(),
            });
        }
        let mut by_kind: HashMap<&'static str, Arc<dyn LaneHandler>> = HashMap::new();
        for handler in handlers {
            let kind = handler.kind();
            if !lanes.contains(&handler.lane()) {
                return Err(TaskCoreError::LaneUndeclared {
                    kind: kind.as_str(),
                    lane: handler.lane().as_str(),
                });
            }
            if by_kind.insert(kind.as_str(), handler).is_some() {
                return Err(TaskCoreError::KindRegisteredTwice {
                    kind: kind.as_str(),
                });
            }
        }
        let mut lane_kinds = Vec::with_capacity(lanes.len());
        for lane in lanes {
            let kinds: Vec<&'static str> = by_kind
                .iter()
                .filter(|(_, handler)| handler.lane() == lane)
                .map(|(kind, _)| *kind)
                .collect();
            if kinds.is_empty() {
                return Err(TaskCoreError::LaneUnused {
                    lane: lane.as_str(),
                });
            }
            lane_kinds.push((lane, kinds));
        }
        let shutdown = config.shutdown;
        let run = Arc::new(RunShared {
            queue,
            config,
            settings,
            metrics,
            handlers: by_kind,
            backlog_read: Mutex::new(None),
        });
        Ok(Built {
            lanes: lane_kinds
                .into_iter()
                .map(|(name, kinds)| {
                    LaneConsumer(Arc::new(Lane {
                        name,
                        kinds,
                        run: Arc::clone(&run),
                    }))
                })
                .collect(),
            cancellations: CancellationConsumer {
                name: format!("{}/cancellations", run.queue.namespace),
                run,
            },
            shutdown,
        })
    }
}

/// Why [`TaskConsumers::run_due`] stopped.
#[cfg(feature = "test-support")]
#[derive(Debug, thiserror::Error)]
pub enum RunDueError {
    /// The consumers' wiring was refused, as [`TaskConsumers::component`] refuses it.
    #[error("the task consumers' wiring was refused")]
    Wiring(#[source] TaskCoreError),
    /// A claim failed.
    #[error("a task claim failed")]
    Claim(#[source] TaskStoreError),
}

#[cfg(feature = "test-support")]
impl TaskConsumers {
    /// Test support (feature `test-support`, `[dev-dependencies]` only): runs every due task of
    /// every lane, and every requested cancellation, to its end now, claiming again until a
    /// claim finds nothing, and returns what the attempts did: `claimed` is how many attempts
    /// ran, and the outcome counters count their dispatch outcomes (`succeeded`, `retried`,
    /// `failed`, `canceled`), so a product test needs no metrics recorder to observe them. A
    /// product test calls it instead of running the component.
    ///
    /// # Errors
    ///
    /// [`RunDueError`].
    pub async fn run_due(self) -> Result<DispatchStats, RunDueError> {
        let built = self.build().map_err(RunDueError::Wiring)?;
        let mut stats = DispatchStats::default();
        loop {
            let mut claimed = built
                .cancellations
                .claim(CANCELLATIONS_AT_ONCE)
                .await
                .map_err(RunDueError::Claim)?;
            for consumer in &built.lanes {
                let available = consumer.concurrency().max(1);
                claimed.extend(
                    consumer
                        .claim(available)
                        .await
                        .map_err(RunDueError::Claim)?,
                );
            }
            if claimed.is_empty() {
                return Ok(stats);
            }
            for task in claimed {
                let outcome = built
                    .cancellations
                    .run
                    .execute(task, CancellationToken::new())
                    .await;
                stats.claimed = stats.claimed.saturating_add(1);
                stats.add_outcome(outcome);
            }
        }
    }
}

/// What every consumer of the queue shares.
struct RunShared {
    queue: TaskQueue,
    config: TaskRunConfig,
    settings: Arc<dyn TaskLaneSettings>,
    metrics: Option<Arc<dyn TaskMetricsRecorder>>,
    handlers: HashMap<&'static str, Arc<dyn LaneHandler>>,
    /// When the backlog was last read for the metrics: once per poll interval across lanes.
    backlog_read: Mutex<Option<Instant>>,
}

impl RunShared {
    fn record(&self, metric: TaskMetric) {
        if let Some(metrics) = &self.metrics {
            metrics.record(metric);
        }
    }

    /// Wakes the queue's consumers when a transition Forge committed queued work.
    fn notify(&self, applied: &Applied) {
        if let Applied::Written { effects, .. } = applied
            && effects.notify == TaskNotify::Consumers
        {
            self.queue.wake();
        }
    }

    /// Reads the namespace's backlog for the metrics, at most once per poll interval.
    async fn record_backlog(&self) {
        if self.metrics.is_none() {
            return;
        }
        let interval = self.settings.poll().interval;
        {
            let mut last = self
                .backlog_read
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if last.is_some_and(|read| read.elapsed() < interval) {
                return;
            }
            *last = Some(Instant::now());
        }
        let queue = &self.queue;
        match queue.store.backlog(&queue.namespace).await {
            Ok((pending, oldest_age)) => self.record(TaskMetric::Backlog {
                pending,
                oldest_age,
            }),
            Err(error) => aster_forge_logging::debug!(
                error = &error as &dyn std::error::Error,
                "reading the task backlog for metrics failed"
            ),
        }
    }

    /// Runs one claimed task through its kind's handler.
    async fn execute(&self, claimed: Claimed, shutdown: CancellationToken) -> TaskDispatchOutcome {
        let Some(handler) = self.handlers.get(claimed.task.row.kind.as_str()) else {
            // Every claim takes only registered kinds.
            return TaskDispatchOutcome::default();
        };
        if claimed.origin == ClaimOrigin::TakenOver {
            self.record(TaskMetric::LeaseTakeover {
                kind: handler.kind(),
            });
        }
        let ended = handler
            .execute(Execution {
                run: self,
                task: claimed.task,
                shutdown,
            })
            .await;
        self.record(TaskMetric::Transition {
            kind: handler.kind(),
            status: ended.as_str(),
        });
        ended.dispatch()
    }

    /// Gives back a claimed task whose handler never started.
    async fn release(&self, claimed: Claimed) -> Result<(), TaskStoreError> {
        let queue = &self.queue;
        let change = TaskChange::Release {
            token: claimed.task.state.token,
        };
        let applied = queue
            .store
            .apply(&queue.namespace, claimed.task.row.id, &change)
            .await?;
        self.notify(&applied);
        Ok(())
    }
}

struct Lane {
    name: TaskLaneName,
    kinds: Vec<&'static str>,
    run: Arc<RunShared>,
}

/// One lane's consumer, run by Forge's consumer runner.
#[derive(Clone)]
pub(crate) struct LaneConsumer(Arc<Lane>);

impl TaskConsumer for LaneConsumer {
    type Task = Claimed;
    type Error = TaskStoreError;

    fn name(&self) -> &'static str {
        self.0.name.as_str()
    }

    fn concurrency(&self) -> usize {
        usize::try_from(self.0.run.settings.limits(self.0.name).local).unwrap_or(usize::MAX)
    }

    fn poll_interval(&self) -> Duration {
        self.0.run.settings.poll().interval
    }

    fn idle_max_interval(&self) -> Duration {
        let poll = self.0.run.settings.poll();
        poll.idle_max.max(poll.interval)
    }

    fn wakeup(&self) -> &TaskWakeup {
        &self.0.run.queue.wakeup
    }

    fn error_kind(&self, error: &TaskStoreError) -> &'static str {
        error.kind()
    }

    async fn claim(&self, available: usize) -> Result<Vec<Claimed>, TaskStoreError> {
        let lane = &self.0;
        let limits = lane.run.settings.limits(lane.name);
        let queue = &lane.run.queue;
        let claimed = queue
            .store
            .claim(&LaneClaim {
                namespace: &queue.namespace,
                lane: lane.name.as_str(),
                kinds: &lane.kinds,
                local: u32::try_from(available).unwrap_or(u32::MAX),
                cluster: limits.cluster,
                lease_ttl: lane.run.config.lease_ttl,
            })
            .await?;
        lane.run.record_backlog().await;
        Ok(claimed)
    }

    async fn execute(
        &self,
        task: Claimed,
        cancellation: CancellationToken,
    ) -> Result<TaskDispatchOutcome, TaskStoreError> {
        Ok(self.0.run.execute(task, cancellation).await)
    }

    async fn release_unstarted(&self, task: Claimed) -> Result<(), TaskStoreError> {
        self.0.run.release(task).await
    }
}

/// The consumer that finishes requested cancellations of every registered kind, outside the
/// lanes' quotas: finishing one runs only the kind's `on_finished_in`.
#[derive(Clone)]
pub(crate) struct CancellationConsumer {
    run: Arc<RunShared>,
    /// `<namespace>/cancellations`, logged as the consumer.
    name: String,
}

impl TaskConsumer for CancellationConsumer {
    type Task = Claimed;
    type Error = TaskStoreError;

    fn name(&self) -> &str {
        &self.name
    }

    fn concurrency(&self) -> usize {
        CANCELLATIONS_AT_ONCE
    }

    fn poll_interval(&self) -> Duration {
        self.run.settings.poll().interval
    }

    fn idle_max_interval(&self) -> Duration {
        let poll = self.run.settings.poll();
        poll.idle_max.max(poll.interval)
    }

    fn wakeup(&self) -> &TaskWakeup {
        &self.run.queue.wakeup
    }

    fn error_kind(&self, error: &TaskStoreError) -> &'static str {
        error.kind()
    }

    async fn claim(&self, available: usize) -> Result<Vec<Claimed>, TaskStoreError> {
        let run = &self.run;
        let kinds: Vec<&str> = run.handlers.keys().copied().collect();
        run.queue
            .store
            .claim_cancellations(
                &run.queue.namespace,
                &kinds,
                u32::try_from(available).unwrap_or(u32::MAX),
                run.config.lease_ttl,
            )
            .await
    }

    async fn execute(
        &self,
        task: Claimed,
        cancellation: CancellationToken,
    ) -> Result<TaskDispatchOutcome, TaskStoreError> {
        Ok(self.run.execute(task, cancellation).await)
    }

    async fn release_unstarted(&self, task: Claimed) -> Result<(), TaskStoreError> {
        self.run.release(task).await
    }
}

/// A kind's handler behind the queue's map of kinds.
trait LaneHandler: Send + Sync {
    fn kind(&self) -> TaskKindName;
    fn lane(&self) -> TaskLaneName;
    fn execute<'a>(
        &'a self,
        execution: Execution<'a>,
    ) -> Pin<Box<dyn Future<Output = Ended> + Send + 'a>>;
}

struct Registered<H>(H);

impl<H: TaskHandler> LaneHandler for Registered<H> {
    fn kind(&self) -> TaskKindName {
        H::KIND
    }

    fn lane(&self) -> TaskLaneName {
        H::LANE
    }

    fn execute<'a>(
        &'a self,
        execution: Execution<'a>,
    ) -> Pin<Box<dyn Future<Output = Ended> + Send + 'a>> {
        Box::pin(attempt::attempt(&self.0, execution))
    }
}
