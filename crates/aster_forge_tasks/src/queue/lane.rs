//! The queue's consumers (#695): one per lane, run by Forge's consumer runner, each claiming its
//! lane's tasks and running them through their kinds' handlers.

use std::collections::HashMap;
use std::future::Future;
use std::num::NonZeroU32;
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use aster_forge_db::DbError;
use aster_forge_db::transaction::{TransactionRef, with_transaction};
use futures::FutureExt as _;
use tokio::time::{Instant, MissedTickBehavior};
use tokio_util::sync::CancellationToken;

use super::context::TaskContext;
use super::handle::TaskQueue;
use super::handler::{TaskEnd, TaskFailure, TaskHandler, TaskRun, TaskStop};
use super::kind::{TaskKindName, TaskLaneName};
use super::metrics::{TaskMetric, TaskMetricsRecorder};
use super::store::TaskStoreError;
use super::store::apply::{Applied, FailureWrite, ProgressWrite, TaskChange};
use super::store::claim::LaneClaim;
use super::store::row::StoredTask;
use super::view::TaskView;
use crate::runtime::temp::task_token_temp_dir;
use crate::{
    BackgroundTaskComponent, LeaseTtl, TaskConsumer, TaskConsumerConfig, TaskCoreError,
    TaskDispatchOutcome, TaskOutcome, TaskPhase, TaskQuarantine, TaskRefusal, TaskRetryClass,
    TaskWakeup, cleanup_task_temp_dir_for_task, default_task_retry_delay_secs,
};
use aster_forge_utils::fs::cleanup_temp_dir;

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
    /// ([`TaskContext::temp_dir`]).
    pub temp_root: String,
    /// The shutdown budget of each lane's consumer.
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

    /// Mounts one consumer per lane on `component`.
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
        let (consumers, shutdown) = self.lane_consumers()?;
        for consumer in consumers {
            component = component.consumer(consumer, shutdown);
        }
        Ok(component)
    }

    /// One consumer per lane, checked as [`Self::component`] says, and their shutdown budget.
    pub(crate) fn lane_consumers(
        self,
    ) -> Result<(Vec<LaneConsumer>, TaskConsumerConfig), TaskCoreError> {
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
        let mut by_lane: HashMap<TaskLaneName, HashMap<&'static str, Arc<dyn LaneHandler>>> =
            lanes.iter().map(|lane| (*lane, HashMap::new())).collect();
        for handler in handlers {
            let kind = handler.kind();
            let Some(kinds) = by_lane.get_mut(&handler.lane()) else {
                return Err(TaskCoreError::LaneUndeclared {
                    kind: kind.as_str(),
                    lane: handler.lane().as_str(),
                });
            };
            // A kind's lane is its type's, so a second handler of it lands in the same map.
            if kinds.insert(kind.as_str(), handler).is_some() {
                return Err(TaskCoreError::KindRegisteredTwice {
                    kind: kind.as_str(),
                });
            }
        }
        let shutdown = config.shutdown;
        let run = Arc::new(RunShared {
            queue,
            config,
            settings,
            metrics,
        });
        let mut consumers = Vec::with_capacity(lanes.len());
        for lane in lanes {
            let handlers = by_lane.remove(&lane).unwrap_or_default();
            if handlers.is_empty() {
                return Err(TaskCoreError::LaneUnused {
                    lane: lane.as_str(),
                });
            }
            consumers.push(LaneConsumer(Arc::new(Lane {
                name: lane,
                kinds: handlers.keys().copied().collect(),
                handlers,
                run: Arc::clone(&run),
            })));
        }
        Ok((consumers, shutdown))
    }
}

#[cfg(feature = "test-support")]
impl TaskConsumers {
    /// Test support (feature `test-support`, `[dev-dependencies]` only): runs every due task of
    /// every lane to its end now, claiming again until a claim finds nothing, and returns how
    /// many attempts ran. A product test calls it instead of running the component.
    ///
    /// # Errors
    ///
    /// The wiring refusals of [`Self::component`], and a claim's [`TaskStoreError`].
    pub async fn run_due(self) -> Result<usize, Box<dyn std::error::Error + Send + Sync>> {
        let (consumers, _) = self.lane_consumers()?;
        let mut ran: usize = 0;
        loop {
            let mut claimed_any = false;
            for consumer in &consumers {
                let available = consumer.concurrency().max(1);
                for task in consumer.claim(available).await? {
                    claimed_any = true;
                    consumer.execute(task, CancellationToken::new()).await?;
                    ran = ran.saturating_add(1);
                }
            }
            if !claimed_any {
                return Ok(ran);
            }
        }
    }
}

/// What every lane's consumer shares.
struct RunShared {
    queue: TaskQueue,
    config: TaskRunConfig,
    settings: Arc<dyn TaskLaneSettings>,
    metrics: Option<Arc<dyn TaskMetricsRecorder>>,
}

impl RunShared {
    fn record(&self, metric: TaskMetric) {
        if let Some(metrics) = &self.metrics {
            metrics.record(metric);
        }
    }
}

struct Lane {
    name: TaskLaneName,
    kinds: Vec<&'static str>,
    handlers: HashMap<&'static str, Arc<dyn LaneHandler>>,
    run: Arc<RunShared>,
}

/// One lane's consumer, run by Forge's consumer runner.
#[derive(Clone)]
pub(crate) struct LaneConsumer(Arc<Lane>);

impl TaskConsumer for LaneConsumer {
    type Task = StoredTask;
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

    async fn claim(&self, available: usize) -> Result<Vec<StoredTask>, TaskStoreError> {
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
        if lane.run.metrics.is_some() {
            match queue.store.backlog(&queue.namespace).await {
                Ok((pending, oldest_age)) => {
                    lane.run.record(TaskMetric::Backlog {
                        pending,
                        oldest_age,
                    });
                }
                Err(error) => aster_forge_logging::debug!(
                    error = &error as &dyn std::error::Error,
                    "reading the task backlog for metrics failed"
                ),
            }
        }
        Ok(claimed)
    }

    async fn execute(
        &self,
        task: StoredTask,
        cancellation: CancellationToken,
    ) -> Result<TaskDispatchOutcome, TaskStoreError> {
        let Some(handler) = self.0.handlers.get(task.row.kind.as_str()) else {
            // The claim takes only the lane's kinds.
            return Ok(TaskDispatchOutcome::default());
        };
        let ended = handler
            .execute(Execution {
                run: &self.0.run,
                task,
                shutdown: cancellation,
            })
            .await;
        self.0.run.record(TaskMetric::Transition {
            kind: handler.kind(),
            status: ended.as_str(),
        });
        Ok(ended.dispatch())
    }

    async fn release_unstarted(&self, task: StoredTask) -> Result<(), TaskStoreError> {
        let queue = &self.0.run.queue;
        queue
            .store
            .apply(
                &queue.namespace,
                task.row.id,
                &TaskChange::Release {
                    token: task.state.token,
                },
            )
            .await
            .map(drop)
    }
}

/// How an attempt ended, for the metrics and the runner's counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ended {
    Succeeded,
    Failed,
    Retry,
    Canceled,
    Released,
    /// The worker no longer held the task, or its outcome could not be written: nothing more is
    /// written, and the task is claimed again once its lease ends.
    Lost,
    FinishFailed,
    SetAside,
}

impl Ended {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Retry => "retry",
            Self::Canceled => "canceled",
            Self::Released => "released",
            Self::Lost => "lost",
            Self::FinishFailed => "finish_failed",
            Self::SetAside => "set_aside",
        }
    }

    fn dispatch(self) -> TaskDispatchOutcome {
        let mut outcome = TaskDispatchOutcome::default();
        match self {
            Self::Succeeded => outcome.succeeded = 1,
            Self::Failed | Self::SetAside => outcome.failed = 1,
            Self::Retry | Self::FinishFailed => outcome.retried = 1,
            Self::Canceled => outcome.canceled = 1,
            Self::Released | Self::Lost => {}
        }
        outcome
    }
}

/// One claimed task about to run.
struct Execution<'a> {
    run: &'a RunShared,
    task: StoredTask,
    shutdown: CancellationToken,
}

/// A kind's handler behind the lane's map of kinds.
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
        Box::pin(attempt(&self.0, execution))
    }
}

/// Runs one attempt of `task` and writes how it ended.
async fn attempt<H: TaskHandler>(handler: &H, execution: Execution<'_>) -> Ended {
    let Execution {
        run,
        task,
        shutdown,
    } = execution;
    let queue = &run.queue;
    let temp_root = run.config.temp_root.as_str();
    let temp_dir = task_token_temp_dir(temp_root, task.row.id, task.state.token);
    let ctx = TaskContext::new(
        queue.store.clone(),
        queue.namespace.clone(),
        &task,
        (run.config.lease_ttl, run.config.heartbeat),
        PathBuf::from(&temp_dir),
        shutdown,
    );
    let finisher = Finisher {
        handler,
        run,
        task: &task,
    };
    let ended = if matches!(task.state.phase, TaskPhase::Canceling { .. }) {
        // A requested cancellation nobody acknowledged: finish it, without running the handler.
        finisher.cancel().await
    } else {
        let view = TaskView::new(task.clone());
        if let Ok(Some(payload)) = view.payload::<H>() {
            run_handler(handler, &finisher, &ctx, &view, payload).await
        } else {
            let failure = TaskFailure::new(
                TaskRetryClass::Never,
                "payload",
                "the payload does not decode as the kind's",
            );
            finisher.fail(&failure).await
        }
    };
    if matches!(
        ended,
        Ended::Succeeded | Ended::Failed | Ended::Canceled | Ended::SetAside
    ) {
        cleanup_task_temp_dir_for_task(temp_root, task.row.id).await;
    } else {
        cleanup_temp_dir(temp_dir).await;
    }
    ended
}

async fn run_handler<H: TaskHandler>(
    handler: &H,
    finisher: &Finisher<'_, H>,
    ctx: &TaskContext,
    view: &TaskView,
    payload: H::Payload,
) -> Ended {
    let run = finisher.run;
    run.record(TaskMetric::HandlerStarted { kind: H::KIND });
    let started = Instant::now();
    let done = CancellationToken::new();
    let running = async {
        let result = AssertUnwindSafe(handler.run(TaskRun::new(view, payload), ctx))
            .catch_unwind()
            .await;
        done.cancel();
        result
    };
    let (result, ()) = tokio::join!(running, heartbeat(ctx, run.config.heartbeat, &done));
    let (stop, invalid_state) = ctx.outcome();
    run.record(TaskMetric::HandlerFinished {
        kind: H::KIND,
        result: match (&result, stop) {
            (Err(_), _) => "panic",
            (Ok(_), Some(_)) => "stopped",
            (Ok(Ok(_)), None) => "ok",
            (Ok(Err(_)), None) => "error",
        },
        duration: started.elapsed(),
    });
    if let Some(message) = invalid_state {
        return finisher
            .fail(&TaskFailure::new(TaskRetryClass::Manual, "state", message))
            .await;
    }
    match stop {
        Some(TaskStop::LeaseLost | TaskStop::RenewalTimedOut | TaskStop::Unconfirmed) => {
            Ended::Lost
        }
        Some(TaskStop::Shutdown) => finisher.release().await,
        Some(TaskStop::CancellationRequested) => finisher.cancel().await,
        // Recorded with its message, handled above.
        Some(TaskStop::InvalidState) | None => match result {
            Ok(Ok(output)) => finisher.succeed(&output, &ctx.last_progress()).await,
            Ok(Err(error)) => finisher.fail(&handler.failure(&error)).await,
            Err(_panic) => {
                let failure = TaskFailure::new(
                    TaskRetryClass::Manual,
                    "panic",
                    "the task's handler panicked",
                );
                finisher.fail(&failure).await
            }
        },
    }
}

/// Renews the lease every `interval` until `done`, or until the worker must stop.
async fn heartbeat(ctx: &TaskContext, interval: Duration, done: &CancellationToken) {
    let mut ticks = tokio::time::interval(interval);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    ticks.tick().await;
    loop {
        tokio::select! {
            biased;
            () = done.cancelled() => return,
            () = ctx.stopped().cancelled() => return,
            _ = ticks.tick() => ctx.heartbeat().await,
        }
    }
}

/// Writes how an attempt ended: an outcome and, when it ends the task, the kind's
/// `on_finished_in`, in one transaction.
struct Finisher<'a, H> {
    handler: &'a H,
    run: &'a RunShared,
    task: &'a StoredTask,
}

/// Why a finishing transaction rolled back.
enum FinishError<E> {
    Store(TaskStoreError),
    Hook(E),
}

impl<E> From<DbError> for FinishError<E> {
    fn from(error: DbError) -> Self {
        Self::Store(TaskStoreError::Database(error))
    }
}

impl<H: TaskHandler> Finisher<'_, H> {
    const fn token(&self) -> crate::ProcessingToken {
        self.task.state.token
    }

    fn retry_delay(&self) -> Duration {
        let attempt = i32::try_from(self.task.state.attempts.saturating_add(1)).unwrap_or(i32::MAX);
        Duration::from_secs(u64::try_from(default_task_retry_delay_secs(attempt)).unwrap_or(0))
    }

    async fn succeed(&self, output: &H::Output, progress: &ProgressWrite) -> Ended {
        let output_json = match serde_json::to_string(output) {
            Ok(json) => json,
            Err(error) => {
                let failure = TaskFailure::new(TaskRetryClass::Manual, "output", error);
                return self.fail(&failure).await;
            }
        };
        let change = TaskChange::Succeed {
            token: self.token(),
            output_json: &output_json,
            progress,
        };
        self.finish(&change, TaskEnd::Succeeded(output)).await
    }

    async fn fail(&self, failure: &TaskFailure) -> Ended {
        let change = TaskChange::Fail {
            token: self.token(),
            class: failure.class(),
            max_attempts: self.handler.max_attempts(),
            retry_delay: self.retry_delay(),
            failure: FailureWrite {
                code: failure.code(),
                message: failure.operator_text(),
                steps_json: None,
            },
        };
        self.finish(&change, TaskEnd::Failed(failure)).await
    }

    async fn cancel(&self) -> Ended {
        let change = TaskChange::AcknowledgeCancel {
            token: self.token(),
        };
        self.finish(&change, TaskEnd::Canceled).await
    }

    async fn release(&self) -> Ended {
        let queue = &self.run.queue;
        let change = TaskChange::Release {
            token: self.token(),
        };
        match queue
            .store
            .apply(&queue.namespace, self.task.row.id, &change)
            .await
        {
            Ok(Applied::Written { .. }) => Ended::Released,
            Ok(Applied::Refused {
                refusal: TaskRefusal::CancellationRequested,
                ..
            }) => self.cancel().await,
            Ok(_) => Ended::Lost,
            Err(error) => self.unwritten(&error),
        }
    }

    /// Writes `change` and, when it ends the task, runs the kind's `on_finished_in` in the same
    /// transaction. A worker outcome refused for a requested cancellation finishes the
    /// cancellation instead; a hook error rolls back and counts as a failed finish.
    async fn finish(&self, change: &TaskChange<'_>, end: TaskEnd<'_, H::Output>) -> Ended {
        let queue = &self.run.queue;
        let id = self.task.row.id;
        let handler = self.handler;
        let finished = with_transaction(&queue.store.db, async |txn| {
            let applied = queue
                .store
                .apply_in(txn, &queue.namespace, id, change)
                .await
                .map_err(FinishError::Store)?;
            if let Applied::Written { task, effects } = &applied
                && effects.outcome.is_some()
            {
                let view = TaskView::new(task.clone());
                handler
                    .on_finished_in(TransactionRef::new(txn), &view, end)
                    .await
                    .map_err(FinishError::Hook)?;
            }
            Ok::<_, FinishError<H::Error>>(applied)
        })
        .await;
        match finished {
            Ok(Applied::Written { effects, .. }) => match effects.outcome {
                Some(TaskOutcome::Succeeded) => Ended::Succeeded,
                Some(TaskOutcome::Failed) => Ended::Failed,
                Some(TaskOutcome::Canceled) => Ended::Canceled,
                None => Ended::Retry,
            },
            Ok(Applied::Refused {
                refusal: TaskRefusal::CancellationRequested,
                ..
            }) => Box::pin(self.cancel()).await,
            Ok(Applied::Refused { .. } | Applied::Purged | Applied::Missing) => Ended::Lost,
            Err(FinishError::Hook(error)) => self.finish_failed(&error).await,
            Err(FinishError::Store(error)) => self.unwritten(&error),
        }
    }

    /// The finishing transaction rolled back on `error`: record it, count the attempt, and
    /// requeue (or set the task aside once its attempts are spent).
    async fn finish_failed(&self, error: &H::Error) -> Ended {
        let failure = self.handler.failure(error);
        let queue = &self.run.queue;
        let change = TaskChange::FinishFailed {
            token: self.token(),
            max_attempts: self.handler.max_attempts(),
            retry_delay: self.retry_delay(),
            failure: FailureWrite {
                code: failure.code(),
                message: failure.operator_text(),
                steps_json: None,
            },
        };
        match queue
            .store
            .apply(&queue.namespace, self.task.row.id, &change)
            .await
        {
            Ok(Applied::Written { effects, .. }) => {
                if effects.quarantine == TaskQuarantine::SetAside {
                    aster_forge_logging::warn!(
                        task_id = self.task.row.id,
                        task_kind = H::KIND.as_str(),
                        error_code = failure.code(),
                        "finishing the task failed on every attempt; it is set aside and \
                         its on_finished_in does not run again"
                    );
                    Ended::SetAside
                } else {
                    aster_forge_logging::info!(
                        task_id = self.task.row.id,
                        task_kind = H::KIND.as_str(),
                        error_code = failure.code(),
                        "finishing the task failed; it runs again after the retry delay"
                    );
                    Ended::FinishFailed
                }
            }
            Ok(_) => Ended::Lost,
            Err(error) => self.unwritten(&error),
        }
    }

    /// The outcome could not be written: the task is claimed again once its lease ends.
    fn unwritten(&self, error: &TaskStoreError) -> Ended {
        aster_forge_logging::warn!(
            task_id = self.task.row.id,
            task_kind = H::KIND.as_str(),
            error = error as &dyn std::error::Error,
            "writing the task's outcome failed; it runs again once its lease ends"
        );
        Ended::Lost
    }
}
