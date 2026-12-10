//! The `SeaORM` entity of `aster_forge_auth_first_account`, private to [`super`]; the migration
//! entry carries the frozen DDL.

use sea_orm::entity::prelude::*;

/// The one row: when the first account was created or imported.
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "aster_forge_auth_first_account")]
pub(super) struct Model {
    /// Always 1.
    #[sea_orm(primary_key, auto_increment = false)]
    pub(super) id: i32,
    /// When the first account was created (microseconds).
    pub(super) created_at: DateTimeUtc,
}

/// No relations.
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub(super) enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
