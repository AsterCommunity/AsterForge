//! The schema names of `aster_forge_tasks` and `aster_forge_task_lanes` the frozen entries use.
//! The entities carry the same names as literals; a test pins them to these.

/// The task queue table.
pub(crate) const TABLE: &str = "aster_forge_tasks";
/// The task id (primary key), the key product tables reference (`ON DELETE CASCADE`).
pub(crate) const ID: &str = "id";
/// The product namespace, a reverse-DNS identifier.
pub(crate) const NAMESPACE: &str = "namespace";
/// The kind's wire value.
pub(crate) const KIND: &str = "kind";
/// The stored status.
pub(crate) const STATUS: &str = "status";
/// The operator-facing name.
pub(crate) const DISPLAY_NAME: &str = "display_name";
/// What an ensured task works on, the ensure's key.
pub(crate) const TARGET: &str = "target";
/// The product's dedupe key, unique within the namespace.
pub(crate) const DEDUPE_KEY: &str = "dedupe_key";
/// The product's scope key (who the task belongs to).
pub(crate) const SUBJECT: &str = "subject";
/// The kind's payload.
pub(crate) const PAYLOAD_JSON: &str = "payload_json";
/// The kind's output, once it succeeded.
pub(crate) const RESULT_JSON: &str = "result_json";
/// The handler's saved state, kept across attempts.
pub(crate) const STATE_JSON: &str = "state_json";
/// The steps and their statuses.
pub(crate) const STEPS_JSON: &str = "steps_json";
/// Progress done.
pub(crate) const PROGRESS_CURRENT: &str = "progress_current";
/// Progress total.
pub(crate) const PROGRESS_TOTAL: &str = "progress_total";
/// The short progress text.
pub(crate) const STATUS_TEXT: &str = "status_text";
/// Attempts that counted.
pub(crate) const ATTEMPT_COUNT: &str = "attempt_count";
/// When a queued task is due.
pub(crate) const NEXT_RUN_AT: &str = "next_run_at";
/// The token the last claim wrote.
pub(crate) const PROCESSING_TOKEN: &str = "processing_token";
/// When the worker's lease ends.
pub(crate) const LEASE_EXPIRES_AT: &str = "lease_expires_at";
/// The worker's last renewal.
pub(crate) const LAST_HEARTBEAT_AT: &str = "last_heartbeat_at";
/// When the current claim was made.
pub(crate) const PROCESSING_STARTED_AT: &str = "processing_started_at";
/// The runtime instance of the last claim, for operators.
pub(crate) const CLAIMED_BY: &str = "claimed_by";
/// When the first claim was made.
pub(crate) const STARTED_AT: &str = "started_at";
/// When the task ended.
pub(crate) const FINISHED_AT: &str = "finished_at";
/// The code of the last failure.
pub(crate) const ERROR_CODE: &str = "error_code";
/// The message of the last failure.
pub(crate) const LAST_ERROR: &str = "last_error";
/// Whether a failed task may be retried by an operator: `manual` or `never`.
pub(crate) const FAILURE_RETRY: &str = "failure_retry";
/// When the task was queued.
pub(crate) const CREATED_AT: &str = "created_at";
/// When the row last changed.
pub(crate) const UPDATED_AT: &str = "updated_at";
/// When a claim, a purge or the executor found the row unreadable and set it aside (`NULL`: it
/// is not). Claims and purges skip a quarantined task; each purge rechecks some and clears the
/// mark of a row that reads again.
pub(crate) const QUARANTINED_AT: &str = "quarantined_at";
/// A consumer's scan for due tasks.
pub(crate) const DUE_INDEX: &str = "idx_aster_forge_tasks_due";
/// A consumer's scan for leases that ended, and the lane's running count.
pub(crate) const LEASE_INDEX: &str = "idx_aster_forge_tasks_lease";
/// An ensure's lookup of the latest task for its target.
pub(crate) const TARGET_INDEX: &str = "idx_aster_forge_tasks_target";
/// A product's listing by subject.
pub(crate) const SUBJECT_INDEX: &str = "idx_aster_forge_tasks_subject";
/// Retention's scan of finished tasks.
pub(crate) const FINISHED_INDEX: &str = "idx_aster_forge_tasks_finished";
/// A purge's recheck and count of the namespace's quarantined tasks.
pub(crate) const QUARANTINED_INDEX: &str = "idx_aster_forge_tasks_quarantined";
/// One task per dedupe key within a namespace.
pub(crate) const DEDUPE_UNIQUE_INDEX: &str = "idx_aster_forge_tasks_dedupe";
/// Every column, in table order.
#[cfg(test)]
pub(crate) const COLUMNS: &[&str] = &[
    ID,
    NAMESPACE,
    KIND,
    STATUS,
    DISPLAY_NAME,
    TARGET,
    DEDUPE_KEY,
    SUBJECT,
    PAYLOAD_JSON,
    RESULT_JSON,
    STATE_JSON,
    STEPS_JSON,
    PROGRESS_CURRENT,
    PROGRESS_TOTAL,
    STATUS_TEXT,
    ATTEMPT_COUNT,
    NEXT_RUN_AT,
    PROCESSING_TOKEN,
    LEASE_EXPIRES_AT,
    LAST_HEARTBEAT_AT,
    PROCESSING_STARTED_AT,
    CLAIMED_BY,
    STARTED_AT,
    FINISHED_AT,
    ERROR_CODE,
    LAST_ERROR,
    FAILURE_RETRY,
    CREATED_AT,
    UPDATED_AT,
    QUARANTINED_AT,
];

/// The lane table: one row per declared lane, the lock a claim serializes its quota on.
pub(crate) const LANES_TABLE: &str = "aster_forge_task_lanes";
/// The lane's namespace.
pub(crate) const LANE_NAMESPACE: &str = "namespace";
/// The lane's name.
pub(crate) const LANE: &str = "lane";
/// The lane table's primary key.
pub(crate) const LANES_PRIMARY_KEY: &str = "pk-aster_forge_task_lanes";
/// Every lane column, in table order.
#[cfg(test)]
pub(crate) const LANE_COLUMNS: &[&str] = &[LANE_NAMESPACE, LANE];

/// The widest namespace: a reverse-DNS identifier.
pub(crate) const NAMESPACE_WIDTH: u32 = 128;
/// The widest kind or lane wire value.
pub(crate) const NAME_WIDTH: u32 = 64;
/// A runtime id's width.
pub(crate) const CLAIMED_BY_WIDTH: u32 = 40;
// The widths the store's validation and cutting share.
pub(crate) use crate::queue::store::entity::task::{
    DISPLAY_NAME_WIDTH, ERROR_CODE_WIDTH, KEY_WIDTH, STATUS_TEXT_WIDTH,
};
