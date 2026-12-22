//! The `SeaORM` entity of `aster_forge_system_config_lock`: one row whose lock serializes
//! dependency-validated configuration writes across transactions, crate-private.

use sea_orm::entity::prelude::*;

/// `SeaORM` model for `aster_forge_system_config_lock`.
#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "aster_forge_system_config_lock")]
pub(crate) struct Model {
    /// Generated id; a `MySQL` generated-key insert on an existing row locks it exclusively.
    #[sea_orm(primary_key)]
    pub(crate) id: i64,
    /// The lock's stable name.
    #[sea_orm(unique, column_type = "String(StringLen::N(128))")]
    pub(crate) name: String,
}

/// `SeaORM` relation marker; the entity defines no relations.
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub(crate) enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
