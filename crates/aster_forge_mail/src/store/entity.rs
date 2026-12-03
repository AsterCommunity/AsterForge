//! The `SeaORM` entity of `aster_forge_mail_outbox`: current state, crate-private. Products use
//! [`super::MailOutboxStore`]; the migration entries carry the frozen DDL.

use sea_orm::entity::prelude::*;

use crate::{MailOutboxStatus, MailTemplateCode, StoredMailPayload};

/// One `aster_forge_mail_outbox` row.
#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "aster_forge_mail_outbox")]
pub(crate) struct Model {
    /// Stable row id.
    #[sea_orm(primary_key)]
    pub(crate) id: i64,
    /// Shared Aster mail template code.
    #[sea_orm(column_type = "String(StringLen::N(64))")]
    pub(crate) template_code: MailTemplateCode,
    /// Recipient email address.
    #[sea_orm(column_type = "String(StringLen::N(255))")]
    pub(crate) to_address: String,
    /// Optional recipient display name.
    #[sea_orm(column_type = "String(StringLen::N(255))")]
    pub(crate) to_name: Option<String>,
    /// Stored template payload JSON.
    #[sea_orm(column_type = "Text")]
    pub(crate) payload_json: StoredMailPayload,
    /// Dispatch status.
    #[sea_orm(column_type = "String(StringLen::N(16))")]
    pub(crate) status: MailOutboxStatus,
    /// Delivery attempt count.
    #[sea_orm(default_value = 0)]
    pub(crate) attempt_count: i32,
    /// Next delivery attempt timestamp.
    pub(crate) next_attempt_at: DateTimeUtc,
    /// Processing claim timestamp.
    pub(crate) processing_started_at: Option<DateTimeUtc>,
    /// Sent timestamp.
    pub(crate) sent_at: Option<DateTimeUtc>,
    /// Last delivery error.
    #[sea_orm(column_type = "Text")]
    pub(crate) last_error: Option<String>,
    /// Row creation timestamp.
    pub(crate) created_at: DateTimeUtc,
    /// Row update timestamp.
    pub(crate) updated_at: DateTimeUtc,
    /// The claim fence: every claim and every sent, retry and failed mark sets it to a new value,
    /// and each one writes only while the row still carries the value it read.
    #[sea_orm(default_value = 0)]
    pub(crate) state_version: i64,
}

/// `SeaORM` relation marker; the entity defines no relations.
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub(crate) enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
