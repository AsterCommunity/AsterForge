//! `aster_forge_external_auth_login_flows`: one row per started sign-in.

use sea_orm::entity::prelude::*;

/// A started sign-in, from the redirect to the provider until its callback.
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "aster_forge_external_auth_login_flows")]
pub(crate) struct Model {
    /// SHA-256 of the `state` parameter (lowercase hex).
    #[sea_orm(
        primary_key,
        auto_increment = false,
        column_type = "String(StringLen::N(64))"
    )]
    pub(crate) state_hash: String,
    /// SHA-256 of the browser secret the sign-in started with.
    #[sea_orm(column_type = "String(StringLen::N(64))")]
    pub(crate) browser_binding_hash: String,
    /// The product provider row the sign-in uses.
    pub(crate) provider_id: i64,
    /// The `OpenID` Connect nonce.
    #[sea_orm(column_type = "String(StringLen::N(512))")]
    pub(crate) nonce: Option<String>,
    /// The PKCE code verifier.
    #[sea_orm(column_type = "String(StringLen::N(256))")]
    pub(crate) pkce_verifier: Option<String>,
    /// The redirect URI sent to the provider.
    #[sea_orm(column_type = "String(StringLen::N(2048))")]
    pub(crate) redirect_uri: String,
    /// Where the browser returns after the sign-in.
    #[sea_orm(column_type = "String(StringLen::N(2048))")]
    pub(crate) return_path: String,
    /// When it started (microsecond precision).
    pub(crate) created_at: DateTimeUtc,
    /// When it stops being accepted (microsecond precision).
    pub(crate) expires_at: DateTimeUtc,
    /// When its callback consumed it.
    pub(crate) consumed_at: Option<DateTimeUtc>,
}

/// No relations.
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub(crate) enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
