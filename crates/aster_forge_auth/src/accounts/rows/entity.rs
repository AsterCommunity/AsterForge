//! The `SeaORM` entity of `aster_forge_auth_accounts`, private to [`super`]; the migration entry
//! carries the frozen DDL.

use sea_orm::entity::prelude::*;

/// One account, live or deleted.
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "aster_forge_auth_accounts")]
pub(super) struct Model {
    /// The internal id; never reused.
    #[sea_orm(primary_key)]
    pub(super) id: i64,
    /// The public id in its canonical text form; never reused.
    #[sea_orm(column_type = "String(StringLen::N(36))", unique)]
    pub(super) public_id: String,
    /// The username; a deleted account keeps it until it is released.
    #[sea_orm(column_type = "String(StringLen::N(64))", unique)]
    pub(super) username: String,
    /// The normalized address; `None` exactly when deleted.
    #[sea_orm(column_type = "String(StringLen::N(254))", unique)]
    pub(super) email: Option<String>,
    /// [`EmailStanding::as_str`](crate::accounts::EmailStanding::as_str); `None` exactly when
    /// deleted.
    #[sea_orm(column_type = "String(StringLen::N(32))")]
    pub(super) email_standing: Option<String>,
    /// When the address was proven; set exactly when the standing is `proven`.
    pub(super) email_proven_at: Option<DateTimeUtc>,
    /// The address a pending email change goes to, for display only.
    #[sea_orm(column_type = "String(StringLen::N(254))")]
    pub(super) pending_email: Option<String>,
    /// The password's hash; `None` without a local password.
    #[sea_orm(column_type = "String(StringLen::N(255))")]
    pub(super) password_hash: Option<String>,
    /// [`AccountStatus::as_str`](crate::accounts::AccountStatus::as_str).
    #[sea_orm(column_type = "String(StringLen::N(16))")]
    pub(super) status: String,
    /// Whether the user has to choose a new password first.
    pub(super) must_change_password: bool,
    /// Whether the account's access review is due: set by a password reset, cleared by the
    /// product once its review page is done.
    #[sea_orm(default_value = false)]
    pub(super) access_review_due: bool,
    /// The session generation, from 1.
    pub(super) session_version: i64,
    /// When the account is removed if it is still awaiting activation: set by a registration,
    /// `None` for every other account (imported ones included).
    pub(super) registration_expires_at: Option<DateTimeUtc>,
    /// When the account was deleted; `None` while it is live.
    pub(super) deleted_at: Option<DateTimeUtc>,
    /// When the account purge finished; `None` until then, and while the account is live.
    pub(super) purged_at: Option<DateTimeUtc>,
    /// When the account was created.
    pub(super) created_at: DateTimeUtc,
    /// Last change, rehashes aside.
    pub(super) updated_at: DateTimeUtc,
}

/// No relations.
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub(super) enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
