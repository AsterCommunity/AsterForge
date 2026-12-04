//! Frozen: creates `aster_forge_auth_verification_tokens` and its indexes. A later change is a
//! new entry.

use aster_forge_db_migration::CreateForgeTable;
use aster_forge_db_migration::ddl::{binary_key, index, timestamp};
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DatabaseBackend;

use super::names;

/// The entry's persistent name, recorded as `com.astercosm.forge.auth/<NAME>`.
pub(super) const NAME: &str = "m20261203_000001_verification_tokens";

pub(super) const ENTRY: CreateForgeTable =
    CreateForgeTable::new(NAME, names::TABLE, create, indexes);

fn create(backend: DatabaseBackend) -> TableCreateStatement {
    Table::create()
        .table(Alias::new(names::TABLE))
        .if_not_exists()
        // Every compared column compares byte for byte: `MySQL`'s default collation would fold
        // case and pad trailing spaces, merging distinct subjects or purposes.
        .col(binary_key(backend, names::SUBJECT, 191).not_null())
        .col(binary_key(backend, names::PURPOSE, 128).not_null())
        .col(binary_key(backend, names::KIND, 8).not_null())
        .col(binary_key(backend, names::TOKEN_HASH, 64).not_null())
        .col(
            ColumnDef::new(Alias::new(names::TARGET))
                .string_len(320)
                .null(),
        )
        .col(
            ColumnDef::new(Alias::new(names::BINDING))
                .string_len(320)
                .null(),
        )
        .col(
            ColumnDef::new(Alias::new(names::ATTEMPTS_LEFT))
                .small_integer()
                .not_null(),
        )
        .col(binary_key(backend, names::ISSUE_ID, 32).not_null())
        .col(timestamp(backend, names::ISSUED_AT).not_null())
        .col(timestamp(backend, names::EXPIRES_AT).not_null())
        .col(timestamp(backend, names::CONSUMED_AT).null())
        .primary_key(
            Index::create()
                .name(names::PRIMARY_KEY)
                .col(Alias::new(names::SUBJECT))
                .col(Alias::new(names::PURPOSE)),
        )
        .to_owned()
}

fn indexes() -> Vec<(&'static str, IndexCreateStatement)> {
    vec![
        (
            names::TOKEN_HASH_INDEX,
            index(names::TOKEN_HASH_INDEX, names::TABLE, &[names::TOKEN_HASH])
                .unique()
                .to_owned(),
        ),
        (
            names::EXPIRES_AT_INDEX,
            index(names::EXPIRES_AT_INDEX, names::TABLE, &[names::EXPIRES_AT]),
        ),
    ]
}
