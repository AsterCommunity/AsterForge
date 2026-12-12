//! The `SeaORM` entity of `aster_forge_auth_invitations`, private to [`super`]; the migration
//! entry carries the frozen DDL.

use sea_orm::entity::prelude::*;

/// One invitation an administrator issued.
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "aster_forge_auth_invitations")]
pub(super) struct Model {
    /// Its id.
    #[sea_orm(primary_key)]
    pub(super) id: i64,
    /// The invited address, normalized; `None` once accepted.
    #[sea_orm(column_type = "String(StringLen::N(254))")]
    pub(super) email: Option<String>,
    /// `pending`, `accepted` or `revoked`.
    #[sea_orm(column_type = "String(StringLen::N(16))")]
    pub(super) status: String,
    /// The account that issued it.
    pub(super) issued_by: Option<i64>,
    /// The account its acceptance created.
    pub(super) accepted_account_id: Option<i64>,
    /// When it was issued (microseconds).
    pub(super) issued_at: DateTimeUtc,
    /// When its link stops working (microseconds).
    pub(super) expires_at: DateTimeUtc,
    /// When it was accepted or revoked (microseconds).
    pub(super) ended_at: Option<DateTimeUtc>,
}

/// No relations.
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub(super) enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
