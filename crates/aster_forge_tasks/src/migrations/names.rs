//! The schema names of `aster_forge_scheduled_tasks` the frozen entries use. The entity carries
//! the same names as literals; a test pins it to these.

/// Scheduled task table name.
pub(crate) const TABLE: &str = "aster_forge_scheduled_tasks";
/// Stable row identifier column.
pub(crate) const ID: &str = "task_id";
/// Product namespace column.
pub(crate) const NAMESPACE: &str = "namespace";
/// Product task name column.
pub(crate) const NAME: &str = "task_name";
/// Operator-facing display name column.
pub(crate) const DISPLAY_NAME: &str = "display_name";
/// Next due timestamp column.
pub(crate) const NEXT_RUN_AT: &str = "next_run_at";
/// Current claim owner column.
pub(crate) const CLAIM_OWNER_ID: &str = "claim_owner_id";
/// Current claim expiry column.
pub(crate) const CLAIM_EXPIRES_AT: &str = "claim_expires_at";
/// Last claim timestamp column.
pub(crate) const LAST_CLAIMED_AT: &str = "last_claimed_at";
/// Last completion timestamp column.
pub(crate) const LAST_FINISHED_AT: &str = "last_finished_at";
/// How many runs in a row failed: 0 while the task is healthy.
pub(crate) const CONSECUTIVE_FAILURES: &str = "consecutive_failures";
/// When the current failure run's first run finished; `NULL` while the task is healthy.
pub(crate) const FAILING_SINCE: &str = "failing_since";
/// The last failure's severity, `degraded` or `failed`; `NULL` while the task is healthy.
pub(crate) const FAILURE_SEVERITY: &str = "failure_severity";
/// The last failure's stable code; `NULL` while the task is healthy.
pub(crate) const LAST_ERROR_CODE: &str = "last_error_code";
/// The last failure's operator text; `NULL` while the task is healthy.
pub(crate) const LAST_ERROR: &str = "last_error";
/// When a run last did work.
pub(crate) const LAST_WORKED_AT: &str = "last_worked_at";
/// What the last run that did work did.
pub(crate) const LAST_SUMMARY: &str = "last_summary";
/// Row creation timestamp column.
pub(crate) const CREATED_AT: &str = "created_at";
/// Row update timestamp column.
pub(crate) const UPDATED_AT: &str = "updated_at";
/// Unique index name for one task per namespace/name pair.
pub(crate) const NAMESPACE_NAME_UNIQUE_INDEX: &str =
    "idx_aster_forge_scheduled_tasks_namespace_name";
/// Index name for due-time claim scans.
pub(crate) const NEXT_RUN_INDEX: &str = "idx_aster_forge_scheduled_tasks_next_run";

/// The scheduled task event table: one row per edge of a task's run status (a failure run
/// starting, a failure run ending) and per run that did work.
pub(crate) const EVENTS_TABLE: &str = "aster_forge_scheduled_task_events";
/// The event id (primary key), the order events are listed in.
pub(crate) const EVENT_ID: &str = "id";
/// The task's product namespace.
pub(crate) const EVENT_NAMESPACE: &str = "namespace";
/// The task's name.
pub(crate) const EVENT_TASK_NAME: &str = "task_name";
/// `worked`, `degraded`, `failed` or `recovered`.
pub(crate) const EVENT: &str = "event";
/// When the run started.
pub(crate) const EVENT_STARTED_AT: &str = "started_at";
/// When the run finished.
pub(crate) const EVENT_FINISHED_AT: &str = "finished_at";
/// What a `worked` run did.
pub(crate) const EVENT_SUMMARY: &str = "summary";
/// A `degraded` or `failed` run's stable code.
pub(crate) const EVENT_ERROR_CODE: &str = "error_code";
/// A `degraded` or `failed` run's operator text.
pub(crate) const EVENT_ERROR: &str = "error";
/// How many runs a `recovered` failure run lasted.
pub(crate) const EVENT_FAILURES: &str = "failures";
/// A namespace's events, newest first.
pub(crate) const EVENTS_NAMESPACE_INDEX: &str = "idx_aster_forge_scheduled_task_events_namespace";
/// Retention's scan of a namespace's events by finish.
pub(crate) const EVENTS_FINISHED_INDEX: &str = "idx_aster_forge_scheduled_task_events_finished";

/// The namespace columns' width: the longest reverse-DNS namespace.
#[expect(
    clippy::cast_possible_truncation,
    reason = "a const: the assertion below fails the build if the limit outgrew a u32"
)]
pub(crate) const NAMESPACE_WIDTH: u32 = aster_forge_utils::reverse_dns::REVERSE_DNS_MAX_LEN as u32;
/// The task name columns' width: the longest scheduled task name.
#[expect(
    clippy::cast_possible_truncation,
    reason = "a const: the assertion below fails the build if the limit outgrew a u32"
)]
pub(crate) const NAME_WIDTH: u32 = crate::SCHEDULED_TASK_NAME_MAX_LEN as u32;
/// The id column's width: namespace, `:` and name.
#[expect(
    clippy::cast_possible_truncation,
    reason = "a const: the assertion below fails the build if the limit outgrew a u32"
)]
pub(crate) const ID_WIDTH: u32 = crate::SCHEDULED_TASK_ID_MAX_LEN as u32;
const _: () = assert!(
    aster_forge_utils::reverse_dns::REVERSE_DNS_MAX_LEN < 65_536
        && crate::SCHEDULED_TASK_ID_MAX_LEN < 65_536
);

// The widths the store's cutting shares.
pub(crate) use crate::scheduled::store::entity::{ERROR_CODE_WIDTH, OPERATOR_TEXT_WIDTH};
