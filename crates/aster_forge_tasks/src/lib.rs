//! Shared background task primitives for Aster services.
//!
//! This crate owns product-neutral task mechanics: step state transitions, typed payload/result
//! serialization, retry classification, erased task-spec adapters, registry generation, runtime
//! worker loops, lease guards, heartbeat loops, lane claiming, dispatch aggregation, drain loops,
//! and task artifact temporary-directory helpers. It deliberately does not own product entities
//! or repositories, product task kind enums, runtime configuration, metrics labels, or concrete
//! task implementations. Product crates keep those boundaries and register their specs and storage
//! adapters explicitly.
//!
//! Features beyond the core:
//!
//! - `store` (implies `runtime`): the `aster_forge_scheduled_tasks` and
//!   `aster_forge_scheduled_task_events` tables, owned by this crate (RFC 0001):
//!   `ScheduledTaskDbStore`, a `ForgeStore` built from a `ForgeReady` that claims firings and
//!   keeps each scheduled task's run status, and the leased group that runs them
//!   (`LeasedScheduledRuntimeConfig`). Runtime-only consumers enable this alone.
//! - `migrations` (implies `store`): the domain's Forge migration set `migrations()` and the
//!   legacy-table import (`legacy`), for the component that runs the migrations.
//! - `test-support` (implies `store`; `[dev-dependencies]` only): `ScheduledTaskDbStore::find`,
//!   a catalogued task's state for product tests, `ScheduledTaskDbStore::record_run`, one run
//!   recorded through the store's own writes, the scheduled catalog's claim protocol
//!   (`ScheduledTaskStore`) for tests that drive it step by step, `TaskWakeup::observe`, a `WakeObserver`
//!   that tells a product test whether its code woke consumers, and (with `runtime`)
//!   `UPKEEP_BATCH`, one upkeep call's limit, for tests that build a larger backlog.
//!
//! Neither feature selects a database TLS backend: the product selects it once on
//! `aster_forge_db`.
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::unreachable,
        clippy::expect_used,
        clippy::panic,
        clippy::unimplemented,
        clippy::todo
    )
)]

mod error;
#[cfg(feature = "migrations")]
mod migrations;
mod queue;
mod runtime;
mod scheduled;
#[cfg(feature = "runtime")]
mod upkeep;

/// Stable component name used for background task workers.
pub const BACKGROUND_TASKS_COMPONENT: &str = "background_tasks";

pub use error::{Result, TaskCoreError};
#[cfg(feature = "migrations")]
pub use migrations::{legacy, migrations};
#[cfg(feature = "runtime")]
pub use queue::consumer::{TaskConsumer, TaskConsumerConfig, TaskRuntimeStatus};
#[cfg(feature = "store")]
pub use queue::context::{TaskContext, TaskProgress};
pub use queue::dispatch::{DispatchStats, TaskDispatchOutcome};
pub use queue::ensure::{EnsuredTask, TaskStatus};
#[cfg(feature = "store")]
pub use queue::handle::{
    CancelOutcome, Enqueued, RetryOutcome, TaskEntry, TaskFilter, TaskKindFilter, TaskQueue,
};
#[cfg(feature = "store")]
pub use queue::handler::{TaskEnd, TaskFailure, TaskHandler, TaskRun, TaskStop};
pub use queue::kind::{TaskKind, TaskKindName, TaskLaneName};
#[cfg(feature = "test-support")]
pub use queue::lane::RunDueError;
#[cfg(feature = "store")]
pub use queue::lane::{LaneLimits, PollIntervals, TaskConsumers, TaskLaneSettings, TaskRunConfig};
pub use queue::lease::{LeaseTooLong, LeaseTtl};
pub use queue::lifecycle::{
    ProcessingToken, TaskEffects, TaskEvent, TaskFailureRetry, TaskLeaseEffect, TaskNotify,
    TaskOutcome, TaskPhase, TaskQuarantine, TaskRefusal, TaskSetAside, TaskState, TaskTransition,
};
pub use queue::metrics::{TaskMetric, TaskMetricsRecorder};
#[cfg(feature = "store")]
pub use queue::new_task::NewTask;
pub use queue::retry::{TaskRetryClass, default_task_retry_delay_secs};
pub use queue::steps::{
    TaskStepInfo, TaskStepSpec, TaskStepStatus, initial_task_steps_from_specs,
    mark_active_step_failed, set_task_step_active, set_task_step_skipped, set_task_step_succeeded,
};
#[cfg(feature = "store")]
pub use queue::store::{TaskField, TaskFieldProblem, TaskStore, TaskStoreError};
#[cfg(feature = "store")]
pub use queue::view::TaskView;
#[cfg(feature = "runtime-component")]
pub use runtime::component::{BACKGROUND_TASKS_SHUTDOWN_PHASE, BackgroundTaskComponent};
#[cfg(feature = "runtime")]
pub use runtime::loops::{BackgroundTasks, PeriodicTask, RecordedTaskHooks, run_periodic_task};
#[cfg(feature = "runtime")]
pub use runtime::shutdown::BACKGROUND_TASK_SHUTDOWN_GRACE;
pub use runtime::temp::{cleanup_task_temp_dir_for_task, task_temp_dir};
#[cfg(feature = "runtime")]
pub use runtime::wakeup::TaskWakeup;
#[cfg(feature = "test-support")]
pub use runtime::wakeup::WakeObserver;
pub use scheduled::dedupe::scheduled_task_dedupe_key;
pub use scheduled::key::{
    SCHEDULED_TASK_ID_MAX_LEN, SCHEDULED_TASK_NAME_MAX_LEN, ScheduledTaskKey, ScheduledTaskName,
    ScheduledTaskNameError,
};
#[cfg(feature = "runtime")]
pub use scheduled::schedule::ScheduledTask;
#[cfg(feature = "store")]
pub use scheduled::schedule::{LeasedScheduledRuntimeConfig, ScheduledRuntimeTaskGroup};
// The catalog's claim protocol is the leased group's; tests drive it directly.
#[cfg(feature = "test-support")]
pub use scheduled::schedule::{
    ScheduledTaskCatalogEntry, ScheduledTaskClaim, ScheduledTaskClaimRenewal,
    ScheduledTaskClaimRequest, ScheduledTaskCompletion, ScheduledTaskEnsured, ScheduledTaskStore,
};
pub use scheduled::status::{
    ScheduledHealth, ScheduledRunEvent, ScheduledRunOutcome, ScheduledRunState,
    ScheduledRunTransition, ScheduledSeverity,
};
#[cfg(feature = "test-support")]
pub use scheduled::store::ScheduledTaskSnapshot;
#[cfg(feature = "store")]
pub use scheduled::store::{
    DOMAIN, ScheduledEvents, ScheduledTaskDbStore, ScheduledTaskEvent, ScheduledTaskField,
    ScheduledTaskFieldProblem, ScheduledTaskStatus, ScheduledTaskStoreError,
};
#[cfg(all(feature = "runtime", feature = "test-support"))]
pub use upkeep::UPKEEP_BATCH;
#[cfg(feature = "runtime")]
pub use upkeep::{
    Retention, RetentionDays, RetentionDaysBounds, RetentionSetting, UpkeepInterval,
    UpkeepIntervalBounds, UpkeepSettings, UpkeepSteps,
};

/// Test support (feature `test-support`, `[dev-dependencies]` only): seams a product's tests
/// drive where its own handlers and consumers meet Forge's runners.
#[cfg(feature = "test-support")]
pub mod testing {
    use std::path::{Path, PathBuf};

    pub use crate::queue::consumer::TaskConsumerReport;
    use crate::{ProcessingToken, TaskConsumer, TaskConsumerConfig, TaskRuntimeStatus};

    /// Runs one lane's consumer loop until `stop_claiming` cancels it, exactly as the component
    /// runs it, and returns the runner's [`TaskConsumerReport`].
    ///
    /// # Errors
    ///
    /// When the consumer's shutdown budget is invalid, or the runner cannot start its wakeup.
    pub async fn run_task_consumer<C: TaskConsumer>(
        consumer: C,
        stop_claiming: tokio_util::sync::CancellationToken,
        config: TaskConsumerConfig,
        status: TaskRuntimeStatus,
    ) -> crate::Result<TaskConsumerReport> {
        crate::queue::consumer::run_task_consumer(consumer, stop_claiming, config, status).await
    }

    /// The scratch directory of one attempt under `temp_root`, for a product test that asserts
    /// a handler wrote its files there.
    #[must_use]
    pub fn task_token_temp_dir(temp_root: &Path, task_id: i64, token: ProcessingToken) -> PathBuf {
        crate::runtime::temp::task_token_temp_dir(temp_root, task_id, token)
    }
}
