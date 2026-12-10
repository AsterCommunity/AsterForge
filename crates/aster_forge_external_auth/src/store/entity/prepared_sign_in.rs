//! `aster_forge_external_auth_prepared_sign_ins`: an account prepared in advance and how it is
//! claimed (K9, design §2.7).

use sea_orm::entity::prelude::*;

/// A prepared sign-in: read and written only under its account's lock.
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "aster_forge_external_auth_prepared_sign_ins")]
pub(crate) struct Model {
    /// The account awaiting its claim.
    #[sea_orm(primary_key, auto_increment = false)]
    pub(crate) account_id: i64,
    /// `external_id` or `authoritative_email`.
    #[sea_orm(column_type = "String(StringLen::N(32))")]
    pub(crate) method: String,
    /// The authoritative-email method's provider.
    pub(crate) provider_id: Option<i64>,
    /// The external-id method's kind (1 `oidc_sub`, 2 `github_id`, 3 `entra_oid`).
    pub(crate) id_kind: Option<i16>,
    /// The issuer, for both methods; compared byte for byte.
    #[sea_orm(column_type = "String(StringLen::N(512))")]
    pub(crate) identity_namespace: String,
    /// The external-id method's id; compared byte for byte.
    #[sea_orm(column_type = "String(StringLen::N(255))")]
    pub(crate) external_id: Option<String>,
}

/// No relations.
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub(crate) enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
