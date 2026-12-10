//! `aster_forge_external_auth_identities`: one row per linked external identity.

use sea_orm::entity::prelude::*;

/// A linked external identity.
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "aster_forge_external_auth_identities")]
pub(crate) struct Model {
    /// Stable row id; imported rows keep theirs.
    #[sea_orm(primary_key)]
    pub(crate) id: i64,
    /// The product account it is linked to (no foreign key).
    pub(crate) account_id: i64,
    /// The product provider row it was linked through (no foreign key).
    pub(crate) provider_id: i64,
    /// Who issues the subject; part of the identity key, compared byte for byte.
    #[sea_orm(column_type = "String(StringLen::N(512))")]
    pub(crate) identity_namespace: String,
    /// The subject at the provider; compared byte for byte.
    #[sea_orm(column_type = "String(StringLen::N(255))")]
    pub(crate) subject: String,
    /// The email the provider reported at the last link or sign-in.
    #[sea_orm(column_type = "String(StringLen::N(255))")]
    pub(crate) email_snapshot: Option<String>,
    /// The display name the provider reported at the last link or sign-in.
    #[sea_orm(column_type = "String(StringLen::N(255))")]
    pub(crate) display_name_snapshot: Option<String>,
    /// When it was linked.
    pub(crate) created_at: DateTimeUtc,
    /// When it last changed.
    pub(crate) updated_at: DateTimeUtc,
    /// The last sign-in through it.
    pub(crate) last_login_at: Option<DateTimeUtc>,
}

/// No relations.
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub(crate) enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
