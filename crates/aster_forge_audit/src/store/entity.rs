//! The `SeaORM` entity of `aster_forge_audit_logs`: current state, crate-private. Products use
//! [`super::AuditLogStore`]; the migration entries carry the frozen DDL.

use sea_orm::entity::prelude::*;

/// One audit log row, with product-neutral string action values.
#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "aster_forge_audit_logs")]
pub(crate) struct Model {
    /// Stable row id.
    #[sea_orm(primary_key)]
    pub(crate) id: i64,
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
    /// Row creation timestamp.
    pub(crate) created_at: DateTimeUtc,
}

/// Audit log relations: none.
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub(crate) enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
