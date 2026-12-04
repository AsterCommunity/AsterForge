//! The `SeaORM` entity of `aster_forge_runtime_leases`: current state, crate-private. Products
//! use [`super::RuntimeLeaseDbStore`]; the migration entries carry the frozen DDL.

use sea_orm::entity::prelude::*;

/// `SeaORM` model for `aster_forge_runtime_leases`.
#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "aster_forge_runtime_leases")]
pub(crate) struct Model {
    /// Stable lease key shared by all service instances.
    #[sea_orm(
        primary_key,
        auto_increment = false,
        column_type = "String(StringLen::N(191))"
    )]
    pub(crate) lease_id: String,
    /// Owner identifier stored by the active process.
    #[sea_orm(column_type = "String(StringLen::N(191))")]
    pub(crate) owner_id: String,
    /// Timestamp after which another owner may take over.
    pub(crate) expires_at: DateTimeUtc,
    /// Timestamp of the last successful acquisition or renewal.
    pub(crate) last_renewed_at: DateTimeUtc,
    /// Row creation timestamp.
    pub(crate) created_at: DateTimeUtc,
    /// Row update timestamp.
    pub(crate) updated_at: DateTimeUtc,
    /// Fencing token: incremented on every acquisition, never on renewal or release.
    #[sea_orm(default_value = 0)]
    pub(crate) generation: i64,
}

/// `SeaORM` relation marker; the entity defines no relations.
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub(crate) enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
