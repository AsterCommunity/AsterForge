//! The `SeaORM` entity of `aster_forge_auth_verification_tokens`: current state, crate-private.
//! Products use [`super::VerificationTokenStore`]; the migration entry carries the frozen DDL.

use sea_orm::entity::prelude::*;

/// The live (or last) token of one subject and purpose.
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "aster_forge_auth_verification_tokens")]
pub(crate) struct Model {
    /// The encoded subject: primary key part 1, so a subject's rows are one key range.
    #[sea_orm(
        primary_key,
        auto_increment = false,
        column_type = "String(StringLen::N(191))"
    )]
    pub(crate) subject: String,
    /// The purpose's reverse-DNS name: primary key part 2.
    #[sea_orm(
        primary_key,
        auto_increment = false,
        column_type = "String(StringLen::N(128))"
    )]
    pub(crate) purpose: String,
    /// `link` or `code`.
    #[sea_orm(column_type = "String(StringLen::N(8))")]
    pub(crate) kind: String,
    /// The secret's hash (lowercase hex), unique.
    #[sea_orm(column_type = "String(StringLen::N(64))", unique)]
    pub(crate) token_hash: String,
    /// What the token carries to its confirmation.
    #[sea_orm(column_type = "String(StringLen::N(320))")]
    pub(crate) target: Option<String>,
    /// What the issuer re-checks at confirmation.
    #[sea_orm(column_type = "String(StringLen::N(320))")]
    pub(crate) binding: Option<String>,
    /// Attempts left: 1 for a link, the policy's attempts for a code; 0 once spent.
    pub(crate) attempts_left: i16,
    /// The issue's fence (32 lowercase hex).
    #[sea_orm(column_type = "String(StringLen::N(32))")]
    pub(crate) issue_id: String,
    /// When the store issued it (whole seconds).
    pub(crate) issued_at: DateTimeUtc,
    /// When it stops verifying (whole seconds).
    pub(crate) expires_at: DateTimeUtc,
    /// When it was consumed; `None` until then.
    pub(crate) consumed_at: Option<DateTimeUtc>,
}

/// No relations.
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub(crate) enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
