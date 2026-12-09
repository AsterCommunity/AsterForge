//! The `SeaORM` entity of `aster_forge_auth_sessions`, private to the accounts module; the
//! migration entry carries the frozen DDL.

use sea_orm::entity::prelude::*;

/// One session of an account.
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "aster_forge_auth_sessions")]
pub(in crate::accounts) struct Model {
    /// The `sid`.
    #[sea_orm(
        primary_key,
        auto_increment = false,
        column_type = "String(StringLen::N(64))"
    )]
    pub(in crate::accounts) id: String,
    /// The account.
    pub(in crate::accounts) account_id: i64,
    /// The account's session version at issue.
    pub(in crate::accounts) session_version: i64,
    /// [`Restriction`](crate::Restriction) as its stored name.
    #[sea_orm(column_type = "String(StringLen::N(32))")]
    pub(in crate::accounts) restriction: String,
    /// When its user last proved who they are.
    pub(in crate::accounts) signed_in_at: DateTimeUtc,
    /// When it was issued.
    pub(in crate::accounts) created_at: DateTimeUtc,
    /// When it ends unless renewed: a browser session's refresh expiry, a bearer token's expiry.
    pub(in crate::accounts) refresh_expires_at: DateTimeUtc,
    /// When it was revoked.
    pub(in crate::accounts) revoked_at: Option<DateTimeUtc>,
    /// [`SessionCredential`](super::SessionCredential) as its stored name.
    #[sea_orm(column_type = "String(StringLen::N(16))")]
    pub(in crate::accounts) kind: String,
    /// A bearer session's token, hashed.
    #[sea_orm(column_type = "String(StringLen::N(64))", unique)]
    pub(in crate::accounts) token_hash: Option<String>,
    /// A browser session's current refresh token id.
    #[sea_orm(column_type = "String(StringLen::N(128))")]
    pub(in crate::accounts) current_refresh_jti: Option<String>,
    /// When a browser session's current pair was issued (whole seconds).
    pub(in crate::accounts) current_issued_at: Option<DateTimeUtc>,
    /// When a browser session's current access token expires (whole seconds).
    pub(in crate::accounts) current_access_expires_at: Option<DateTimeUtc>,
    /// The refresh token's id the last rotation replaced.
    #[sea_orm(column_type = "String(StringLen::N(128))")]
    pub(in crate::accounts) previous_refresh_jti: Option<String>,
    /// When the last rotation happened.
    pub(in crate::accounts) rotated_at: Option<DateTimeUtc>,
}

/// No relations.
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub(in crate::accounts) enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
