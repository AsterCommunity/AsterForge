//! `aster_forge_auth_totp_factors`: one row per account that used MFA, the account's MFA lock: a
//! TOTP factor, an enrolment, or neither (only recovery codes).

use sea_orm::entity::prelude::*;

/// One account's TOTP factor.
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "aster_forge_auth_totp_factors")]
pub(crate) struct Model {
    /// The product's account id.
    #[sea_orm(primary_key, auto_increment = false)]
    pub(crate) account_id: i64,
    /// The active secret, sealed; `None` until an enrolment is confirmed.
    #[sea_orm(column_type = "String(StringLen::N(512))")]
    pub(crate) secret_envelope: Option<String>,
    /// When the active secret was confirmed.
    pub(crate) enabled_at: Option<DateTimeUtc>,
    /// The latest step accepted for the active secret: the replay marker.
    pub(crate) last_used_step: Option<i64>,
    /// A secret being enrolled, sealed; replaces the active one when confirmed.
    #[sea_orm(column_type = "String(StringLen::N(512))")]
    pub(crate) pending_envelope: Option<String>,
    /// When the pending secret stops being confirmable.
    pub(crate) pending_expires_at: Option<DateTimeUtc>,
    /// Last change.
    pub(crate) updated_at: DateTimeUtc,
}

/// No relations.
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub(crate) enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
