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

#[cfg(feature = "runtime-component")]
mod component;
#[cfg(feature = "runtime")]
mod consumer;
mod dedupe;
mod dispatch;
mod ensure;
mod error;
mod execution;
mod heartbeat;
mod lease;
#[cfg(feature = "migrations")]
mod migrations;
mod registry;
mod retry;
#[cfg(feature = "runtime")]
mod runtime;
mod runtime_metadata;
#[cfg(feature = "runtime")]
mod schedule;
mod schedule_key;
mod spec;
mod steps;
#[cfg(feature = "store")]
mod store;
mod temp;
#[cfg(feature = "runtime")]
mod wakeup;

/// Stable component name used for background task workers.
pub const BACKGROUND_TASKS_COMPONENT: &str = "background_tasks";

#[cfg(feature = "runtime-component")]
pub use component::{
    BACKGROUND_TASKS_SHUTDOWN_PHASE, BackgroundTaskRuntimeComponent,
    BackgroundTaskRuntimeComponentFromShutdown, BackgroundTaskRuntimeDefinitionsComponent,
    BackgroundTaskRuntimeDefinitionsComponentFromShutdown, background_task_component,
    background_task_component_from_shutdown, background_task_component_with_definitions,
    background_task_component_with_definitions_from_shutdown,
};
#[cfg(feature = "runtime")]
pub use consumer::{
    TaskConsumer, TaskConsumerConfig, TaskConsumerReport, TaskRuntimeStatus, run_task_consumer,
};
pub use dedupe::scheduled_task_dedupe_key;
pub use dispatch::{
    ClaimableTaskRecord, ClaimedTask, DispatchLane, DispatchStats, TaskClaimCandidate,
    TaskClaimRequest, TaskClaimStore, TaskDispatchOutcome, TaskLaneConfig, available_lane_capacity,
    claim_due_for_lane, claim_limit_to_u64, dispatch_lanes, drain_dispatcher,
    run_claimed_task_batch, run_with_concurrency_limit, task_claim_candidates,
};
pub use ensure::{
    EnsuredTask, LifecycleTaskRecord, TaskEnqueueOutcome, TaskLifecycleState, ensure_active_task,
};
pub use error::{Result, TaskCodecStep, TaskCoreError};
pub use execution::{
    ClaimedTaskExecutionConfig, ClaimedTaskExecutionStore, ExecutableTaskRecord,
    TaskPermanentFailure, TaskRetryUpdate, boxed_task_future, process_claimed_task,
    run_claimed_task_batch_with_store,
};
pub use heartbeat::{
    TaskHeartbeatOutcome, TaskHeartbeatStore, evaluate_heartbeat_result, run_task_heartbeat_loop,
    spawn_task_heartbeat_with_interval, stop_task_heartbeat,
};
pub use lease::{
    TaskExecutionContext, TaskLease, TaskLeaseGuard, task_lease_expires_at,
    task_lease_renewal_timeout,
};
#[cfg(feature = "migrations")]
pub use migrations::{legacy, migrations};
pub use registry::TaskRecord;
pub use retry::{TaskRetryClass, default_task_retry_delay_secs};
#[cfg(feature = "runtime")]
pub use runtime::{
    BACKGROUND_TASK_DISPATCH_ERROR_BACKOFF_CAP, BACKGROUND_TASK_SHUTDOWN_GRACE,
    BackgroundTaskDispatchBackoff, BackgroundTaskDispatchIteration, BackgroundTaskDispatchTrigger,
    BackgroundTasks, PeriodicTask, RecordedTaskHooks, effective_dispatch_base_interval,
    effective_dispatch_max_interval, effective_jitter_cap, periodic_sleep_duration,
    run_dispatch_worker, run_leased_background_tasks, run_periodic_task,
    run_recorded_task_iteration,
};
pub use runtime_metadata::{RegisteredRuntimeTaskKind, RuntimeTaskDefinition, RuntimeTaskName};
#[cfg(feature = "runtime")]
pub use schedule::{
    LeasedScheduledRuntimeConfig, ScheduledPeriodicTask, ScheduledRuntimeTaskGroup,
    ScheduledTaskCatalogEntry, ScheduledTaskClaim, ScheduledTaskClaimRenewal,
    ScheduledTaskClaimRequest, ScheduledTaskCompletion, ScheduledTaskStore,
    run_scheduled_claim_renewal_loop, run_scheduled_periodic_task, scheduled_claim_renew_interval,
};
pub use schedule_key::{
    SCHEDULED_TASK_ID_MAX_LEN, SCHEDULED_TASK_NAME_MAX_LEN, ScheduledTaskKey, ScheduledTaskName,
    ScheduledTaskNameError,
};
pub use spec::{
    BackgroundTaskSpec, ErasedBackgroundTaskSpec, TaskProcessFuture, TaskSpecAdapter,
    decode_payload_as, decode_result_as, serialize_payload, serialize_result,
};
pub use steps::{
    TaskStepInfo, TaskStepSpec, TaskStepStatus, initial_task_steps_from_specs,
    mark_active_step_failed, set_task_step_active, set_task_step_skipped, set_task_step_succeeded,
};
#[cfg(feature = "test-support")]
pub use store::ScheduledTaskSnapshot;
#[cfg(feature = "store")]
pub use store::{
    DOMAIN, ScheduledTaskDbStore, ScheduledTaskField, ScheduledTaskFieldProblem,
    ScheduledTaskStoreError,
};
pub use temp::{
    cleanup_task_temp_dir_for_lease_in_root, cleanup_task_temp_dir_for_task_in_root,
    prepare_task_temp_dir_in_root, task_temp_dir, task_token_temp_dir,
};
#[cfg(feature = "runtime")]
pub use wakeup::TaskWakeup;
#[cfg(feature = "test-support")]
pub use wakeup::WakeObserver;
