//! `aster_forge_task_lanes`: one row per declared lane, which a claim locks to serialize the
//! lane's cluster quota.

use sea_orm::entity::prelude::*;

/// `SeaORM` model for `aster_forge_task_lanes`.
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "aster_forge_task_lanes")]
pub(crate) struct Model {
    /// The product namespace.
    #[sea_orm(
        primary_key,
        auto_increment = false,
        column_type = "String(StringLen::N(128))"
    )]
    pub(crate) namespace: String,
    /// The lane's name.
    #[sea_orm(
        primary_key,
        auto_increment = false,
        column_type = "String(StringLen::N(64))"
    )]
    pub(crate) lane: String,
}

/// `SeaORM` relation marker; the entity defines no relations.
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub(crate) enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
