//! The `SeaORM` entities of `aster_forge_scheduled_tasks` (here) and
//! `aster_forge_scheduled_task_events` ([`event`]): current state, crate-private. Products use
//! [`super::ScheduledTaskDbStore`]; the migration entries carry the frozen DDL.

use sea_orm::entity::prelude::*;

pub(crate) mod event;

/// The widest error code (the task's last one, a `failed` event's).
pub(crate) const ERROR_CODE_WIDTH: u32 = 64;
/// The widest summary or error text, in characters: the store cuts what it writes there.
pub(crate) const OPERATOR_TEXT_WIDTH: u32 = 512;

/// `SeaORM` model for `aster_forge_scheduled_tasks`.
#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "aster_forge_scheduled_tasks")]
pub(crate) struct Model {
    /// The task key's id, `<namespace>:<task name>` (`ScheduledTaskKey::id`).
    #[sea_orm(
        primary_key,
        auto_increment = false,
        column_type = "String(StringLen::N(191))"
    )]
    pub(crate) task_id: String,
    /// Product namespace, a reverse-DNS identifier (at most `REVERSE_DNS_MAX_LEN` bytes).
    #[sea_orm(column_type = "String(StringLen::N(128))")]
    pub(crate) namespace: String,
    /// Task name (at most `SCHEDULED_TASK_NAME_MAX_LEN` bytes).
    #[sea_orm(column_type = "String(StringLen::N(62))")]
    pub(crate) task_name: String,
    /// Operator-facing display name.
    #[sea_orm(column_type = "String(StringLen::N(191))")]
    pub(crate) display_name: String,
    /// Next due timestamp.
    pub(crate) next_run_at: DateTimeUtc,
    /// Runtime owner currently claiming this due run.
    #[sea_orm(column_type = "String(StringLen::N(191))")]
    pub(crate) claim_owner_id: Option<String>,
    /// Timestamp after which another runtime may reclaim this due run.
    pub(crate) claim_expires_at: Option<DateTimeUtc>,
    /// Timestamp of the last successful claim.
    pub(crate) last_claimed_at: Option<DateTimeUtc>,
    /// Timestamp of the last successful completion: when the last run finished, by the
    /// runner's clock.
    pub(crate) last_finished_at: Option<DateTimeUtc>,
    /// How many runs in a row failed: 0 while healthy (the default an import leaves).
    #[sea_orm(default_value = 0)]
    pub(crate) consecutive_failures: i32,
    /// When the current failure run's first run finished; `None` while healthy.
    pub(crate) failing_since: Option<DateTimeUtc>,
    /// The last failure's severity, `degraded` or `failed`; `None` while healthy.
    #[sea_orm(column_type = "String(StringLen::N(16))")]
    pub(crate) failure_severity: Option<String>,
    /// The last failure's stable code; `None` while healthy.
    #[sea_orm(column_type = "String(StringLen::N(64))")]
    pub(crate) last_error_code: Option<String>,
    /// The last failure's operator text; `None` while healthy.
    #[sea_orm(column_type = "String(StringLen::N(512))")]
    pub(crate) last_error: Option<String>,
    /// When a run last did work.
    pub(crate) last_worked_at: Option<DateTimeUtc>,
    /// What the last run that did work did.
    #[sea_orm(column_type = "String(StringLen::N(512))")]
    pub(crate) last_summary: Option<String>,
    /// Row creation timestamp.
    pub(crate) created_at: DateTimeUtc,
    /// Row update timestamp.
    pub(crate) updated_at: DateTimeUtc,
}

/// `SeaORM` relation marker; the entity defines no relations.
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub(crate) enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
