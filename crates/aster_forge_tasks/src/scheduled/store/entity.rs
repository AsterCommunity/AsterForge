//! The `SeaORM` entity of `aster_forge_scheduled_tasks`: current state, crate-private. Products
//! use [`super::ScheduledTaskDbStore`]; the migration entries carry the frozen DDL.

use sea_orm::entity::prelude::*;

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
    /// Timestamp of the last successful completion.
    pub(crate) last_finished_at: Option<DateTimeUtc>,
    /// Row creation timestamp.
    pub(crate) created_at: DateTimeUtc,
    /// Row update timestamp.
    pub(crate) updated_at: DateTimeUtc,
}

/// `SeaORM` relation marker; the entity defines no relations.
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub(crate) enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
