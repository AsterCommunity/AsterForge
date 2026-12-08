//! The `SeaORM` entity of `aster_forge_audit_logs`: current state, crate-private. Products use
//! [`super::AuditLogStore`]; the migration entries carry the frozen DDL.

use aster_forge_utils::idempotency_key::{IdempotencyKey, IdempotencyKeyError};
use sea_orm::entity::prelude::*;

use super::AuditLogTruncation;

/// One audit log row, with product-neutral string action values.
#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "aster_forge_audit_logs")]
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
    /// Actor user id. System events use `0`.
    #[sea_orm(default_value = 0)]
    pub(crate) user_id: i64,
    /// Stable action wire value.
    #[sea_orm(column_type = "String(StringLen::N(64))")]
    pub(crate) action: String,
    /// Target entity type.
    #[sea_orm(column_type = "String(StringLen::N(64))")]
    pub(crate) entity_type: String,
    /// Optional target entity id.
    pub(crate) entity_id: Option<i64>,
    /// Optional target entity display name.
    #[sea_orm(column_type = "String(StringLen::N(255))")]
    pub(crate) entity_name: Option<String>,
    /// Optional product-owned JSON detail payload.
    #[sea_orm(column_type = "Text")]
    pub(crate) details: Option<String>,
    /// Optional client IP.
    #[sea_orm(column_type = "String(StringLen::N(128))")]
    pub(crate) ip_address: Option<String>,
    /// Optional user-agent.
    #[sea_orm(column_type = "String(StringLen::N(512))")]
    pub(crate) user_agent: Option<String>,
    /// What the store changed to fit the free text above.
    #[sea_orm(column_type = "String(StringLen::N(255))")]
    pub(crate) truncated: Option<TruncationColumn>,
    /// Row creation timestamp.
    pub(crate) created_at: DateTimeUtc,
}

/// An [`IdempotencyKey`] as the column stores it. Rows are read through the key's rules, so a
/// value written outside the store fails the read instead of entering an entry unchecked.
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

/// An [`AuditLogTruncation`] as the column stores it, a JSON object.
#[derive(Clone, Debug, PartialEq, Eq, DeriveValueType)]
#[sea_orm(
    value_type = "String",
    from_str = "TruncationColumn::parse",
    to_str = "TruncationColumn::to_json",
    column_type = "String(sea_orm::sea_query::StringLen::N(255))"
)]
pub(crate) struct TruncationColumn(pub(crate) AuditLogTruncation);

impl TruncationColumn {
    /// `None` for an entry stored as requested.
    pub(crate) fn of(truncated: AuditLogTruncation) -> Option<Self> {
        (!truncated.is_empty()).then_some(Self(truncated))
    }

    fn parse(value: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(value).map(Self)
    }

    fn to_json(&self) -> String {
        self.0.to_json().unwrap_or_default()
    }
}

/// Audit log relations: none.
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub(crate) enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
