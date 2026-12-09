//! The `SeaORM` entity of `aster_forge_auth_pending_sign_ins`, private to the accounts module; the
//! migration entry carries the frozen DDL.

use sea_orm::entity::prelude::*;

/// One sign-in waiting for its second factor.
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "aster_forge_auth_pending_sign_ins")]
pub(in crate::accounts) struct Model {
    /// The pending sign-in's id.
    #[sea_orm(
        primary_key,
        auto_increment = false,
        column_type = "String(StringLen::N(64))"
    )]
    pub(in crate::accounts) id: String,
    /// Its token, hashed.
    #[sea_orm(column_type = "String(StringLen::N(64))", unique)]
    pub(in crate::accounts) token_hash: String,
    /// The account signing in.
    pub(in crate::accounts) account_id: i64,
    /// The account's session version when the first factor passed.
    pub(in crate::accounts) session_version: i64,
    /// When the first factor passed.
    pub(in crate::accounts) created_at: DateTimeUtc,
    /// When it ends.
    pub(in crate::accounts) expires_at: DateTimeUtc,
}

/// No relations.
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub(in crate::accounts) enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
