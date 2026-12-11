//! The `SeaORM` entity of `aster_forge_auth_pending_sign_ins`: its migration is the accounts domain's,
//! and the kernel's session and sign-in code writes it. The migration entry carries the frozen
//! DDL.

use sea_orm::entity::prelude::*;

/// One sign-in waiting for its second factor.
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "aster_forge_auth_pending_sign_ins")]
pub(crate) struct Model {
    /// The pending sign-in's id.
    #[sea_orm(
        primary_key,
        auto_increment = false,
        column_type = "String(StringLen::N(64))"
    )]
    pub(crate) id: String,
    /// Its token, hashed.
    #[sea_orm(column_type = "String(StringLen::N(64))", unique)]
    pub(crate) token_hash: String,
    /// The account signing in.
    pub(crate) account_id: i64,
    /// The account's session version when the first factor passed.
    pub(crate) session_version: i64,
    /// When the first factor passed.
    pub(crate) created_at: DateTimeUtc,
    /// When it ends.
    pub(crate) expires_at: DateTimeUtc,
    /// Whether the first factor was a password reset's (`SessionOrigin::PasswordReset`).
    #[sea_orm(default_value = false)]
    pub(crate) opened_by_reset: bool,
}

/// No relations.
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub(crate) enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
