//! Frozen once released: creates `aster_forge_auth_verification_cooldowns` (one row per allowance
//! slot) and its index. A later change is a new entry.

use aster_forge_db_migration::ddl::{binary_key, timestamp};
use aster_forge_db_migration::{CreateForgeTable, ForgeIndex, ForgeTableName};
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DatabaseBackend;

use super::names;

/// The entry's persistent name, recorded as `com.astercosm.forge.auth/<NAME>`.
pub(super) const NAME: &str = "m20261203_000002_verification_cooldowns";

pub(super) const ENTRY: CreateForgeTable = CreateForgeTable::new(
    NAME,
    ForgeTableName::new(names::COOLDOWN_TABLE),
    create,
    &[ForgeIndex::new(
        names::AVAILABLE_AT_INDEX,
        &[names::AVAILABLE_AT],
    )],
);

fn create(backend: DatabaseBackend) -> TableCreateStatement {
    Table::create()
        .table(Alias::new(names::COOLDOWN_TABLE))
        .if_not_exists()
        // Both key columns compare byte for byte: `MySQL`'s default collation would fold case
        // and pad trailing spaces, merging distinct purposes or digests.
        .col(binary_key(backend, names::SUBJECT_DIGEST, 64).not_null())
        .col(binary_key(backend, names::PURPOSE, 128).not_null())
        .col(
            ColumnDef::new(Alias::new(names::PERIOD_SECS))
                .integer()
                .not_null(),
        )
        .col(
            ColumnDef::new(Alias::new(names::SLOT))
                .small_integer()
                .not_null(),
        )
        .col(timestamp(backend, names::AVAILABLE_AT).not_null())
        // Digest first, so an account's slots of every purpose are one key range.
        .primary_key(
            Index::create()
                .name(names::COOLDOWN_PRIMARY_KEY)
                .col(Alias::new(names::SUBJECT_DIGEST))
                .col(Alias::new(names::PURPOSE))
                .col(Alias::new(names::PERIOD_SECS))
                .col(Alias::new(names::SLOT)),
        )
        .to_owned()
}
