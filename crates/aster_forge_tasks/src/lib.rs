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
//! - `store` (implies `runtime`): the `aster_forge_scheduled_tasks` table, owned by this crate
//!   (RFC 0001): `ScheduledTaskDbStore`, a `ForgeStore` built from a `ForgeReady` and the
//!   database implementation of `ScheduledTaskStore`. Runtime-only consumers enable this alone.
//! - `migrations` (implies `store`): the domain's Forge migration set `migrations()` and the
//!   legacy-table import (`legacy`), for the component that runs the migrations.
//! - `test-support` (implies `store`; `[dev-dependencies]` only): `ScheduledTaskDbStore::find`,
//!   a catalogued task's state for product tests, and `TaskWakeup::observe`, a `WakeObserver`
//!   that tells a product test whether its code woke consumers.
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

/// Stable component name used for background task workers.
pub const BACKGROUND_TASKS_COMPONENT: &str = "background_tasks";

pub use error::{Result, TaskCodecStep, TaskCoreError};
#[cfg(feature = "migrations")]
pub use migrations::{legacy, migrations};
#[cfg(feature = "runtime")]
pub use queue::consumer::{TaskConsumer, TaskConsumerConfig, TaskRuntimeStatus};
#[cfg(feature = "store")]
pub use queue::context::{TaskContext, TaskProgress};
#[cfg(feature = "test-support")]
pub use queue::dispatch::drain_dispatcher;
pub use queue::dispatch::{
    ClaimableTaskRecord, ClaimedTask, DispatchLane, DispatchStats, TaskClaimCandidate,
    TaskClaimRequest, TaskClaimStore, TaskDispatchOutcome, TaskLaneConfig, available_lane_capacity,
    claim_due_for_lane, claim_limit_to_u64, task_claim_candidates,
};
pub use queue::ensure::{
    EnsuredTask, LifecycleTaskRecord, TaskEnqueueOutcome, TaskLifecycleState, ensure_active_task,
};
#[cfg(feature = "test-support")]
pub use queue::execution::run_claimed_task_batch_with_store;
pub use queue::execution::{
    ClaimedTaskExecutionConfig, ClaimedTaskExecutionStore, ExecutableTaskRecord,
    TaskPermanentFailure, TaskRetryUpdate, process_claimed_task,
};
#[cfg(feature = "store")]
pub use queue::handle::{CancelOutcome, Enqueued, RetryOutcome, TaskEntry, TaskFilter, TaskQueue};
#[cfg(feature = "store")]
pub use queue::handler::{TaskEnd, TaskFailure, TaskHandler, TaskRun, TaskStop};
pub use queue::heartbeat::{
    TaskHeartbeatOutcome, TaskHeartbeatStore, spawn_task_heartbeat_with_interval,
};
pub use queue::kind::{TaskKind, TaskKindName, TaskLaneName};
#[cfg(feature = "store")]
pub use queue::lane::{LaneLimits, PollIntervals, TaskConsumers, TaskLaneSettings, TaskRunConfig};
pub use queue::lease::{LeaseTooLong, LeaseTtl, TaskExecutionContext, TaskLease, TaskLeaseGuard};
pub use queue::lifecycle::{
    ProcessingToken, TaskEffects, TaskEvent, TaskFailureRetry, TaskLeaseEffect, TaskNotify,
    TaskOutcome, TaskPhase, TaskQuarantine, TaskRefusal, TaskState, TaskTransition,
};
pub use queue::metrics::{TaskMetric, TaskMetricsRecorder};
#[cfg(feature = "store")]
pub use queue::new_task::NewTask;
pub use queue::registry::TaskRecord;
pub use queue::retry::{TaskRetryClass, default_task_retry_delay_secs};
pub use queue::spec::{
    BackgroundTaskSpec, ErasedBackgroundTaskSpec, TaskProcessFuture, TaskSpecAdapter,
    decode_payload_as, decode_result_as, serialize_payload, serialize_result,
};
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
pub use runtime::loops::{
    BACKGROUND_TASK_SHUTDOWN_GRACE, BackgroundTasks, PeriodicTask, RecordedTaskHooks,
    run_periodic_task,
};
pub use runtime::temp::{
    cleanup_task_temp_dir_for_lease, cleanup_task_temp_dir_for_task, prepare_task_temp_dir,
    task_temp_dir, task_token_temp_dir,
};
#[cfg(feature = "runtime")]
pub use runtime::wakeup::TaskWakeup;
#[cfg(feature = "test-support")]
pub use runtime::wakeup::WakeObserver;
pub use scheduled::dedupe::scheduled_task_dedupe_key;
pub use scheduled::key::{
    SCHEDULED_TASK_ID_MAX_LEN, SCHEDULED_TASK_NAME_MAX_LEN, ScheduledTaskKey, ScheduledTaskName,
    ScheduledTaskNameError,
};
pub use scheduled::metadata::{RegisteredRuntimeTaskKind, RuntimeTaskDefinition, RuntimeTaskName};
#[cfg(feature = "store")]
pub use scheduled::schedule::{LeasedScheduledRuntimeConfig, ScheduledRuntimeTaskGroup};
#[cfg(feature = "runtime")]
pub use scheduled::schedule::{
    ScheduledTaskCatalogEntry, ScheduledTaskClaim, ScheduledTaskClaimRenewal,
    ScheduledTaskClaimRequest, ScheduledTaskCompletion,
};
#[cfg(feature = "test-support")]
pub use scheduled::store::ScheduledTaskSnapshot;
#[cfg(feature = "store")]
pub use scheduled::store::{
    DOMAIN, ScheduledTaskDbStore, ScheduledTaskField, ScheduledTaskFieldProblem,
    ScheduledTaskStoreError,
};
