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
/// Run consumers with `BackgroundTaskComponent::consumer` (feature `runtime-component`):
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
    fn name(&self) -> &str;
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
            drain_timeout: crate::runtime::shutdown::DEFAULT_CONSUMER_DRAIN_TIMEOUT,
            cancellation_timeout: crate::runtime::shutdown::DEFAULT_CONSUMER_CANCELLATION_TIMEOUT,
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
    /// A leased scheduled group's lease: its supervisor reports whether the lease store answers
    /// (#640), in place of the claim outcomes a consumer reports.
    #[cfg(feature = "store")]
    lease: Option<aster_forge_runtime::RuntimeLeaseHealth>,
}

/// One runner's liveness and readiness, read by the product's role health. An empty queue is
/// healthy.
///
/// Forge makes one for every runner it starts: each consumer of a `BackgroundTaskComponent`
/// (`consumer_statuses`, feature `runtime-component`) and each `LeasedScheduledRuntimeConfig`
/// (`status`, feature `store`). A product's tests build an unstarted one with
/// [`Self::unstarted`] (or `Default`) to include in role health without running a runner. A
/// clone reads the same runner.
#[derive(Clone)]
pub struct TaskRuntimeStatus(Arc<ConsumerStatusInner>);

impl TaskRuntimeStatus {
    /// The status of a runner about to be made: not running, not ready. For a product's role
    /// health tests; Forge builds the status of every runner it starts itself.
    #[must_use]
    pub fn unstarted() -> Self {
        Self(Arc::default())
    }

    /// The status of a runner about to be made: not running, not ready.
    #[cfg(any(feature = "runtime-component", feature = "test-support"))]
    pub(crate) fn new() -> Self {
        Self::unstarted()
    }

    /// The status of a leased scheduled group, ready while its lease's store answers (a healthy
    /// standby included).
    #[cfg(feature = "store")]
    pub(crate) fn observing_lease(lease: aster_forge_runtime::RuntimeLeaseHealth) -> Self {
        Self(Arc::new(ConsumerStatusInner {
            lease: Some(lease),
            ..ConsumerStatusInner::default()
        }))
    }

    /// Local worker liveness, independent from remote-store availability or leader ownership.
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.0.running.load(Ordering::Acquire)
    }
    #[cfg(any(feature = "runtime-component", feature = "store"))]
    pub(crate) fn start(&self) -> RunningGuard {
        self.0.running.store(true, Ordering::Release);
        RunningGuard(self.clone())
    }
    #[cfg(feature = "runtime-component")]
    /// A claim answered: the consumer is initialized and its last claim did not fail.
    pub(crate) fn observe_claim_answered(&self) {
        self.0.initialized.store(true, Ordering::Release);
        self.0.claim_failed.store(false, Ordering::Release);
    }

    /// Reports whether the runner is ready to claim work: running, initialized, not draining,
    /// and without an observed claim failure.
    #[must_use]
    pub fn ready(&self) -> bool {
        #[cfg(feature = "store")]
        if let Some(lease) = &self.0.lease {
            return self.0.running.load(Ordering::Acquire)
                && lease.observed()
                && lease.available()
                && !self.0.draining.load(Ordering::Acquire);
        }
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

impl Default for TaskRuntimeStatus {
    fn default() -> Self {
        Self::unstarted()
    }
}

#[cfg(any(feature = "runtime-component", feature = "store"))]
pub(crate) struct RunningGuard(TaskRuntimeStatus);
#[cfg(any(feature = "runtime-component", feature = "store"))]
impl Drop for RunningGuard {
    fn drop(&mut self) {
        self.0.0.running.store(false, Ordering::Release);
        self.0.0.active.store(0, Ordering::Release);
    }
}

#[cfg(feature = "runtime-component")]
mod runner;
#[cfg(all(feature = "runtime-component", feature = "test-support"))]
pub use runner::TaskConsumerReport;
#[cfg(feature = "runtime-component")]
pub(crate) use runner::run_task_consumer;

#[cfg(all(test, feature = "runtime-component"))]
mod tests;
