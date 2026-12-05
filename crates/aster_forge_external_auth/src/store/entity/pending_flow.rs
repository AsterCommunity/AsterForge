//! `aster_forge_external_auth_pending_flows`: a callback that needs another step (email
//! verification, a password, a second factor) before its identity is linked.

use sea_orm::entity::prelude::*;

/// A pending sign-in and, once offered, the account its identity may be linked to.
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "aster_forge_external_auth_pending_flows")]
pub(crate) struct Model {
    /// SHA-256 of the flow token (lowercase hex).
    #[sea_orm(
        primary_key,
        auto_increment = false,
        column_type = "String(StringLen::N(64))"
    )]
    pub(crate) flow_hash: String,
    /// SHA-256 of the browser secret, copied from the login flow.
    #[sea_orm(column_type = "String(StringLen::N(64))")]
    pub(crate) browser_binding_hash: String,
    /// The product provider row, copied from the login flow.
    pub(crate) provider_id: i64,
    /// The identity's namespace.
    #[sea_orm(column_type = "String(StringLen::N(512))")]
    pub(crate) identity_namespace: String,
    /// The identity's subject.
    #[sea_orm(column_type = "String(StringLen::N(255))")]
    pub(crate) subject: String,
    /// The email the provider asserted as verified.
    #[sea_orm(column_type = "String(StringLen::N(255))")]
    pub(crate) provider_email: Option<String>,
    /// The display name the provider reported.
    #[sea_orm(column_type = "String(StringLen::N(255))")]
    pub(crate) display_name: Option<String>,
    /// The username the provider suggested.
    #[sea_orm(column_type = "String(StringLen::N(255))")]
    pub(crate) preferred_username: Option<String>,
    /// Where the browser returns, copied from the login flow.
    #[sea_orm(column_type = "String(StringLen::N(2048))")]
    pub(crate) return_path: String,
    /// The account the identity may be linked to, once offered.
    pub(crate) offer_account_id: Option<i64>,
    /// Why: `confirmed_email` or `password`.
    #[sea_orm(column_type = "String(StringLen::N(16))")]
    pub(crate) offer_basis: Option<String>,
    /// The confirmed email an offer rests on.
    #[sea_orm(column_type = "String(StringLen::N(255))")]
    pub(crate) offer_email: Option<String>,
    /// When it was created (microsecond precision).
    pub(crate) created_at: DateTimeUtc,
    /// When it stops being accepted (microsecond precision).
    pub(crate) expires_at: DateTimeUtc,
    /// When it was consumed.
    pub(crate) consumed_at: Option<DateTimeUtc>,
}

/// No relations.
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub(crate) enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
