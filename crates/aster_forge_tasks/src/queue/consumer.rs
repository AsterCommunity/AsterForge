//! Independently running, capacity-bounded consumers for durable task stores.
//!
//! Consumers never acquire a scheduler leader lease. The store atomically claims at most the
//! requested number of tasks, and task execution retains the existing processing-token fences.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::TaskDispatchOutcome;

/// Product adapter for one independently consumable task lane.
///
/// Run consumers with [`BackgroundTaskComponent::consumer`](crate::BackgroundTaskComponent::consumer):
/// Forge owns the runner, its shutdown and its [`TaskRuntimeStatus`].
pub trait TaskConsumer: Clone + Send + Sync + 'static {
    /// A durably claimed task, including its processing-token lease.
    type Task: Send + 'static;
    /// Product error, mapped at the product persistence/execution boundary. The runner logs it
    /// at DEBUG only, its chain escaped: its text may hold personal data. WARN carries
    /// [`Self::error_kind`].
    type Error: std::error::Error + Send + Sync + 'static;

    /// Stable product-defined consumer/lane identity, logged as `consumer`; never a task payload
    /// or user value.
    fn name(&self) -> &'static str;
    /// Current maximum executions owned by this process. Zero pauses acquisition.
    fn concurrency(&self) -> usize;
    /// Maximum idle polling delay. Notifications are an optimization, never a prerequisite.
    fn poll_interval(&self) -> Duration;
    /// Maximum adaptive idle delay; defaults to fixed polling.
    fn idle_max_interval(&self) -> Duration {
        self.poll_interval()
    }
    /// Broadcast enqueue/config signal. Each runner subscribes independently before startup.
    fn wakeup(&self) -> &crate::TaskWakeup;
    /// Bounded error classification, logged at WARN as `error_kind`.
    fn error_kind(&self, _error: &Self::Error) -> &'static str {
        "unknown"
    }
    /// Atomically claims no more than `available` tasks, applying any cluster-wide quota.
    fn claim(
        &self,
        available: usize,
    ) -> impl Future<Output = Result<Vec<Self::Task>, Self::Error>> + Send;
    /// Executes with heartbeat, fencing, retry and cooperative cancellation.
    fn execute(
        &self,
        task: Self::Task,
        cancellation: CancellationToken,
    ) -> impl Future<Output = Result<TaskDispatchOutcome, Self::Error>> + Send;
    /// Releases a claimed task whose handler has never started, using its original token fence.
    fn release_unstarted(
        &self,
        task: Self::Task,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;
}

/// Two-stage shutdown budget. Running work drains before cooperative cancellation is requested.
#[derive(Debug, Clone, Copy)]
pub struct TaskConsumerConfig {
    /// Time budget for in-flight work to finish before cancellation is requested.
    pub drain_timeout: Duration,
    /// Time budget for cooperative cancellation to complete after the drain phase.
    pub cancellation_timeout: Duration,
}

impl TaskConsumerConfig {
    pub(crate) fn validate(self) -> crate::Result<()> {
        self.drain_timeout
            .checked_add(self.cancellation_timeout)
            .filter(|budget| *budget <= Duration::from_hours(24))
            .ok_or(crate::TaskCoreError::ShutdownBudgetTooLong { max_hours: 24 })?;
        Ok(())
    }
}

impl aster_forge_config::ValidatableConfig for TaskConsumerConfig {
    fn validate(&self) -> aster_forge_config::Result<()> {
        (*self).validate().map_err(|error| {
            aster_forge_config::ConfigCoreError::invalid_section("task consumer", error)
        })
    }
}

impl Default for TaskConsumerConfig {
    fn default() -> Self {
        Self {
            drain_timeout: Duration::from_secs(20),
            cancellation_timeout: Duration::from_secs(5),
        }
    }
}

#[derive(Default)]
struct ConsumerStatusInner {
    running: AtomicBool,
    initialized: AtomicBool,
    draining: AtomicBool,
    claim_failed: AtomicBool,
    active: AtomicUsize,
}

/// One runner's liveness and readiness, read by the product's role health. An empty queue is
/// healthy.
///
/// Only Forge makes one, for the runner it belongs to: each consumer of a
/// [`BackgroundTaskComponent`](crate::BackgroundTaskComponent)
/// ([`consumer_statuses`](crate::BackgroundTaskComponent::consumer_statuses)) and each
/// [`LeasedScheduledRuntimeConfig`](crate::LeasedScheduledRuntimeConfig)
/// ([`status`](crate::LeasedScheduledRuntimeConfig::status)). A clone reads the same runner.
#[derive(Clone)]
pub struct TaskRuntimeStatus(Arc<ConsumerStatusInner>);

impl TaskRuntimeStatus {
    /// The status of a runner about to be made: not running, not ready.
    pub(crate) fn new() -> Self {
        Self(Arc::default())
    }

    /// Test support (feature `test-support`, `[dev-dependencies]` only): the status of a runner
    /// that never starts, for product tests of role health.
    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn unstarted() -> Self {
        Self::new()
    }

    /// Local worker liveness, independent from remote-store availability or leader ownership.
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.0.running.load(Ordering::Acquire)
    }
    pub(crate) fn start(&self) -> RunningGuard {
        self.0.running.store(true, Ordering::Release);
        RunningGuard(self.clone())
    }
    pub(crate) fn observe_available(&self, available: bool) {
        self.0.initialized.store(true, Ordering::Release);
        self.0.claim_failed.store(!available, Ordering::Release);
    }

    /// Reports whether the runner is ready to claim work: running, initialized, not draining,
    /// and without an observed claim failure.
    #[must_use]
    pub fn ready(&self) -> bool {
        self.0.running.load(Ordering::Acquire)
            && self.0.initialized.load(Ordering::Acquire)
            && !self.0.draining.load(Ordering::Acquire)
            && !self.0.claim_failed.load(Ordering::Acquire)
    }

    /// Returns the number of tasks currently executing in this runner.
    #[must_use]
    pub fn active(&self) -> usize {
        self.0.active.load(Ordering::Acquire)
    }
}

pub(crate) struct RunningGuard(TaskRuntimeStatus);
impl Drop for RunningGuard {
    fn drop(&mut self) {
        self.0.0.running.store(false, Ordering::Release);
        self.0.0.active.store(0, Ordering::Release);
    }
}

#[cfg(feature = "runtime-component")]
mod runner;
#[cfg(feature = "runtime-component")]
pub(crate) use runner::run_task_consumer;

#[cfg(all(test, feature = "runtime-component"))]
mod tests;
