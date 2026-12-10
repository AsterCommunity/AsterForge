//! The `SeaORM` entity of `aster_forge_mail_outbox`: current state, crate-private. Products use
//! [`super::MailOutboxStore`]; the migration entries carry the frozen DDL.

use aster_forge_utils::id::{RuntimeId, RuntimeIdError};
use aster_forge_utils::idempotency_key::{IdempotencyKey, IdempotencyKeyError};
use sea_orm::entity::prelude::*;

use crate::{MailOutboxStatus, MailTemplateCode, StoredMailPayload};

/// One `aster_forge_mail_outbox` row.
#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "aster_forge_mail_outbox")]
pub(crate) struct Model {
    /// Stable row id.
    #[sea_orm(primary_key)]
    pub(crate) id: i64,
    /// The caller's idempotency key: unique, compared byte for byte.
    #[sea_orm(column_type = "String(StringLen::N(191))", unique)]
    pub(crate) idempotency_key: KeyColumn,
    /// SHA-256 of the request the row was created from (`super::digest`).
    #[sea_orm(column_type = "Binary(32)")]
    pub(crate) request_digest: Vec<u8>,
    /// The product's template code.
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
    /// The current claim's deadline, written by the claim from the claimant's own takeover
    /// window (#239): a processing row may be taken over once it has passed.
    pub(crate) claim_stale_at: Option<DateTimeUtc>,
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
    /// The runtime instance that claimed the row last, for operators. Never part of a fence.
    #[sea_orm(column_type = "String(StringLen::N(40))")]
    pub(crate) claimed_by: Option<ClaimantColumn>,
    /// What makes a later mail supersede this one while it is unsent (#149): SHA-256 of the
    /// purpose and the normalized recipient (`super::supersede`); `None` when it supersedes
    /// nothing.
    #[sea_orm(column_type = "Binary(32)")]
    pub(crate) supersede_key: Option<Vec<u8>>,
}

/// An [`IdempotencyKey`] as the column stores it. Rows are read through the key's rules, so a
/// value written outside the store fails the read instead of entering delivery unchecked.
#[derive(Clone, Debug, PartialEq, Eq, DeriveValueType)]
#[sea_orm(
    value_type = "String",
    from_str = "KeyColumn::parse",
    to_str = "KeyColumn::as_str",
    column_type = "String(sea_orm::sea_query::StringLen::N(191))"
)]
pub(crate) struct KeyColumn(pub(crate) IdempotencyKey);

impl KeyColumn {
    fn parse(value: &str) -> Result<Self, IdempotencyKeyError> {
        IdempotencyKey::parse(value).map(Self)
    }

    fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

/// A [`RuntimeId`] as the `claimed_by` column stores it, read through the id's rules.
#[derive(Clone, Debug, PartialEq, Eq, DeriveValueType)]
#[sea_orm(
    value_type = "String",
    from_str = "ClaimantColumn::parse",
    to_str = "ClaimantColumn::as_str",
    column_type = "String(sea_orm::sea_query::StringLen::N(40))"
)]
pub(crate) struct ClaimantColumn(pub(crate) RuntimeId);

impl ClaimantColumn {
    fn parse(value: &str) -> Result<Self, RuntimeIdError> {
        RuntimeId::parse(value).map(Self)
    }

    fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

/// `SeaORM` relation marker; the entity defines no relations.
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub(crate) enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
