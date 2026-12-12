//! `aster_forge_tasks`: one row per queued task, from its enqueue to its retention.

use sea_orm::entity::prelude::*;

// The widths the store's validation and cutting use; the migration names share them.

/// The widest target, dedupe key or subject.
pub(crate) const KEY_WIDTH: u32 = 191;
/// The widest display name.
pub(crate) const DISPLAY_NAME_WIDTH: u32 = 512;
/// The widest status text.
pub(crate) const STATUS_TEXT_WIDTH: u32 = 255;
/// The widest error code.
pub(crate) const ERROR_CODE_WIDTH: u32 = 64;
/// The longest failure message the store keeps, in bytes: operator text, cut there at a
/// character (`FreeText::bytes`). The column is a large text (`mediumtext` on `MySQL`), so the
/// cut is the store's choice of how much of a message is worth keeping, the same on every
/// backend.
pub(crate) const LAST_ERROR_MAX_BYTES: usize = 65_535;
/// The largest JSON value (payload, result, saved state, steps) a task stores, in bytes. The
/// columns are `mediumtext` on `MySQL` (16 MiB); the limit leaves room for a write that carries
/// three of them in one statement within [`TaskStore`](super::super::TaskStore)'s minimum
/// `max_allowed_packet`.
pub(crate) const TASK_JSON_MAX_BYTES: usize = 4 * 1024 * 1024;

/// `SeaORM` model for `aster_forge_tasks`.
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "aster_forge_tasks")]
pub(crate) struct Model {
    /// The task id.
    #[sea_orm(primary_key)]
    pub(crate) id: i64,
    /// The product namespace.
    #[sea_orm(column_type = "String(StringLen::N(128))")]
    pub(crate) namespace: String,
    /// The kind's wire value.
    #[sea_orm(column_type = "String(StringLen::N(64))")]
    pub(crate) kind: String,
    /// The status's wire value.
    #[sea_orm(column_type = "String(StringLen::N(16))")]
    pub(crate) status: String,
    /// The operator-facing name.
    #[sea_orm(column_type = "String(StringLen::N(512))")]
    pub(crate) display_name: String,
    /// What an ensured task works on.
    #[sea_orm(column_type = "String(StringLen::N(191))")]
    pub(crate) target: Option<String>,
    /// The product's dedupe key.
    #[sea_orm(column_type = "String(StringLen::N(191))")]
    pub(crate) dedupe_key: Option<String>,
    /// The product's scope key.
    #[sea_orm(column_type = "String(StringLen::N(191))")]
    pub(crate) subject: Option<String>,
    /// The kind's payload.
    #[sea_orm(column_type = "Text")]
    pub(crate) payload_json: String,
    /// The kind's output, once it succeeded.
    #[sea_orm(column_type = "Text")]
    pub(crate) result_json: Option<String>,
    /// The handler's saved state.
    #[sea_orm(column_type = "Text")]
    pub(crate) state_json: Option<String>,
    /// The steps and their statuses.
    #[sea_orm(column_type = "Text")]
    pub(crate) steps_json: Option<String>,
    /// Progress done.
    pub(crate) progress_current: i64,
    /// Progress total.
    pub(crate) progress_total: i64,
    /// The short progress text.
    #[sea_orm(column_type = "String(StringLen::N(255))")]
    pub(crate) status_text: Option<String>,
    /// Attempts that counted.
    pub(crate) attempt_count: i32,
    /// When a queued task is due.
    pub(crate) next_run_at: DateTimeUtc,
    /// The token the last claim wrote.
    pub(crate) processing_token: i64,
    /// When the worker's lease ends.
    pub(crate) lease_expires_at: Option<DateTimeUtc>,
    /// The worker's last renewal.
    pub(crate) last_heartbeat_at: Option<DateTimeUtc>,
    /// When the current claim was made.
    pub(crate) processing_started_at: Option<DateTimeUtc>,
    /// The runtime instance of the last claim.
    #[sea_orm(column_type = "String(StringLen::N(40))")]
    pub(crate) claimed_by: Option<String>,
    /// When the first claim was made.
    pub(crate) started_at: Option<DateTimeUtc>,
    /// When the task ended.
    pub(crate) finished_at: Option<DateTimeUtc>,
    /// The code of the last failure.
    #[sea_orm(column_type = "String(StringLen::N(64))")]
    pub(crate) error_code: Option<String>,
    /// The message of the last failure.
    #[sea_orm(column_type = "Text")]
    pub(crate) last_error: Option<String>,
    /// `manual` or `never`, once failed.
    #[sea_orm(column_type = "String(StringLen::N(8))")]
    pub(crate) failure_retry: Option<String>,
    /// When the task was queued.
    pub(crate) created_at: DateTimeUtc,
    /// When the row last changed.
    pub(crate) updated_at: DateTimeUtc,
    /// When the row was set aside; `None` while it is not.
    pub(crate) quarantined_at: Option<DateTimeUtc>,
    /// Why: `unreadable` or `finish` ([`super::super::quarantine::Quarantine`]).
    #[sea_orm(column_type = "String(StringLen::N(16))")]
    pub(crate) quarantined_for: Option<String>,
}

/// `SeaORM` relation marker; the entity defines no relations.
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub(crate) enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
