//! `aster_forge_auth_recovery_codes`: the hashes of an account's recovery codes.

use sea_orm::entity::prelude::*;

/// One recovery code of one account.
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "aster_forge_auth_recovery_codes")]
pub(crate) struct Model {
    /// Row id.
    #[sea_orm(primary_key)]
    pub(crate) id: i64,
    /// The product's account id.
    pub(crate) account_id: i64,
    /// The code's hash (lowercase hex SHA-256).
    #[sea_orm(column_type = "String(StringLen::N(64))")]
    pub(crate) code_hash: String,
    /// When the code was used; `None` while it is unused.
    pub(crate) used_at: Option<DateTimeUtc>,
    /// When the code was generated.
    pub(crate) created_at: DateTimeUtc,
}

/// No relations.
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub(crate) enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
