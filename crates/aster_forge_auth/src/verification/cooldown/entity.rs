//! The `SeaORM` entity of `aster_forge_auth_verification_cooldowns`: current state,
//! crate-private. Products use [`super::CooldownStore`]; the migration entry carries the frozen
//! DDL.

use sea_orm::entity::prelude::*;

/// The cooldown of one purpose and subject.
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "aster_forge_auth_verification_cooldowns")]
pub(crate) struct Model {
    /// The purpose's reverse-DNS name: primary key part 1.
    #[sea_orm(
        primary_key,
        auto_increment = false,
        column_type = "String(StringLen::N(128))"
    )]
    pub(crate) purpose: String,
    /// The keyed digest of the encoded subject (64 lowercase hex): primary key part 2. The
    /// subject itself (an address, say) is never stored.
    #[sea_orm(
        primary_key,
        auto_increment = false,
        column_type = "String(StringLen::N(64))"
    )]
    pub(crate) subject_digest: String,
    /// When the next start is allowed (whole seconds); the epoch for a row no start has used.
    pub(crate) available_at: DateTimeUtc,
}

/// No relations.
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub(crate) enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
