//! A product's own table of roles, as the tests' product keeps it: the source of an
//! [`AccountScope`](aster_forge_auth::accounts::AccountScope) and the table a restriction is
//! applied to.

use sea_orm::entity::prelude::*;

/// One account's role.
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "product_roles")]
pub struct Model {
    /// The row id.
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: i64,
    /// The account.
    pub account_id: i64,
    /// The role.
    pub role: String,
}

/// No relations.
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
