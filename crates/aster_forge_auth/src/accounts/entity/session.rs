//! The `SeaORM` entity of `aster_forge_auth_sessions`: its migration is the accounts domain's,
//! and the kernel's session and sign-in code writes it. The migration entry carries the frozen
//! DDL.

use sea_orm::entity::prelude::*;

/// One session of an account.
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "aster_forge_auth_sessions")]
pub(crate) struct Model {
    /// The `sid`.
    #[sea_orm(
        primary_key,
        auto_increment = false,
        column_type = "String(StringLen::N(64))"
    )]
    pub(crate) id: String,
    /// The account.
    pub(crate) account_id: i64,
    /// The account's session version at issue.
    pub(crate) session_version: i64,
    /// [`Restriction`](crate::tokens::Restriction) as its stored name.
    #[sea_orm(column_type = "String(StringLen::N(32))")]
    pub(crate) restriction: String,
    /// When its user last proved who they are.
    pub(crate) signed_in_at: DateTimeUtc,
    /// When it was issued.
    pub(crate) created_at: DateTimeUtc,
    /// When it ends unless renewed: a browser session's refresh expiry, a bearer token's expiry.
    pub(crate) refresh_expires_at: DateTimeUtc,
    /// When it was revoked.
    pub(crate) revoked_at: Option<DateTimeUtc>,
    /// [`SessionCredential`](super::SessionCredential) as its stored name.
    #[sea_orm(column_type = "String(StringLen::N(16))")]
    pub(crate) kind: String,
    /// A bearer session's token, hashed.
    #[sea_orm(column_type = "String(StringLen::N(64))", unique)]
    pub(crate) token_hash: Option<String>,
    /// A browser session's current refresh token id.
    #[sea_orm(column_type = "String(StringLen::N(128))")]
    pub(crate) current_refresh_jti: Option<String>,
    /// When a browser session's current pair was issued (whole seconds).
    pub(crate) current_issued_at: Option<DateTimeUtc>,
    /// When a browser session's current access token expires (whole seconds).
    pub(crate) current_access_expires_at: Option<DateTimeUtc>,
    /// The refresh token's id the last rotation replaced.
    #[sea_orm(column_type = "String(StringLen::N(128))")]
    pub(crate) previous_refresh_jti: Option<String>,
    /// When the last rotation happened.
    pub(crate) rotated_at: Option<DateTimeUtc>,
    /// Whether a password reset's first factor opened it (`SessionOrigin::PasswordReset`); never
    /// a bearer session.
    #[sea_orm(default_value = false)]
    pub(crate) opened_by_reset: bool,
}

/// No relations.
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub(crate) enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
