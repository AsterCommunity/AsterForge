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
/// Row creation timestamp column.
pub(crate) const CREATED_AT: &str = "created_at";
/// Row update timestamp column.
pub(crate) const UPDATED_AT: &str = "updated_at";
/// Unique index name for one task per namespace/name pair.
pub(crate) const NAMESPACE_NAME_UNIQUE_INDEX: &str =
    "idx_aster_forge_scheduled_tasks_namespace_name";
/// Index name for due-time claim scans.
pub(crate) const NEXT_RUN_INDEX: &str = "idx_aster_forge_scheduled_tasks_next_run";
/// Every column, in table order.
#[cfg(test)]
pub(crate) const COLUMNS: &[&str] = &[
    ID,
    NAMESPACE,
    NAME,
    DISPLAY_NAME,
    NEXT_RUN_AT,
    CLAIM_OWNER_ID,
    CLAIM_EXPIRES_AT,
    LAST_CLAIMED_AT,
    LAST_FINISHED_AT,
    CREATED_AT,
    UPDATED_AT,
];
