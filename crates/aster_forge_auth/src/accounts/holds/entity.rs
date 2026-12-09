//! The `SeaORM` entity of `aster_forge_auth_username_holds`, private to [`super`]; the migration
//! entry carries the frozen DDL.

use sea_orm::entity::prelude::*;

/// One username a registration claimed: held until `held_until`, or a placeholder (the epoch)
/// that holds nothing.
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "aster_forge_auth_username_holds")]
pub(super) struct Model {
    /// The username, as an account would have it.
    #[sea_orm(
        primary_key,
        auto_increment = false,
        column_type = "String(StringLen::N(64))"
    )]
    pub(super) username: String,
    /// Until when the name is held (microseconds); the epoch for a placeholder.
    pub(super) held_until: DateTimeUtc,
}

/// No relations.
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub(super) enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
