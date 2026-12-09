//! The `SeaORM` entity of `aster_forge_auth_verification_cooldowns`: current state,
//! crate-private. Products use [`super::CooldownStore`]; the migration entry carries the frozen
//! DDL.

use sea_orm::entity::prelude::*;

/// One slot of an allowance window of one purpose and subject.
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "aster_forge_auth_verification_cooldowns")]
pub(crate) struct Model {
    /// The keyed digest of the encoded subject (64 lowercase hex): primary key part 1. The
    /// subject itself (an address, say) is never stored.
    #[sea_orm(
        primary_key,
        auto_increment = false,
        column_type = "String(StringLen::N(64))"
    )]
    pub(crate) subject_digest: String,
    /// The purpose's reverse-DNS name: primary key part 2.
    #[sea_orm(
        primary_key,
        auto_increment = false,
        column_type = "String(StringLen::N(128))"
    )]
    pub(crate) purpose: String,
    /// The window's period in seconds (1 to 86400): primary key part 3. A window is named by
    /// its period.
    #[sea_orm(primary_key, auto_increment = false)]
    pub(crate) period_secs: i32,
    /// The slot's number within the window, from 0: primary key part 4.
    #[sea_orm(primary_key, auto_increment = false)]
    pub(crate) slot: i16,
    /// When the slot is free again (microseconds); the epoch for a slot no take has used.
    pub(crate) available_at: DateTimeUtc,
}

/// No relations.
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub(crate) enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
