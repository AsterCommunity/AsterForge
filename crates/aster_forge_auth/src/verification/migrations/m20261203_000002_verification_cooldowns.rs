//! Frozen: creates `aster_forge_auth_verification_cooldowns` and its index. A later change is a
//! new entry.

use aster_forge_db_migration::CreateForgeTable;
use aster_forge_db_migration::ddl::{binary_key, index, timestamp};
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DatabaseBackend;

use super::names;

/// The entry's persistent name, recorded as `com.astercosm.forge.auth/<NAME>`.
pub(super) const NAME: &str = "m20261203_000002_verification_cooldowns";

pub(super) const ENTRY: CreateForgeTable =
    CreateForgeTable::new(NAME, names::COOLDOWN_TABLE, create, indexes);

fn create(backend: DatabaseBackend) -> TableCreateStatement {
    Table::create()
        .table(Alias::new(names::COOLDOWN_TABLE))
        .if_not_exists()
        // Both key columns compare byte for byte: `MySQL`'s default collation would fold case
        // and pad trailing spaces, merging distinct purposes or digests.
        .col(binary_key(backend, names::PURPOSE, 128).not_null())
        .col(binary_key(backend, names::SUBJECT_DIGEST, 64).not_null())
        .col(timestamp(backend, names::AVAILABLE_AT).not_null())
        .primary_key(
            Index::create()
                .name(names::COOLDOWN_PRIMARY_KEY)
                .col(Alias::new(names::PURPOSE))
                .col(Alias::new(names::SUBJECT_DIGEST)),
        )
        .to_owned()
}

fn indexes() -> Vec<(&'static str, IndexCreateStatement)> {
    vec![(
        names::AVAILABLE_AT_INDEX,
        index(
            names::AVAILABLE_AT_INDEX,
            names::COOLDOWN_TABLE,
            &[names::AVAILABLE_AT],
        ),
    )]
}
