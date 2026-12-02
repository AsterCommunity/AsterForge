//! Frozen: creates `aster_forge_verification_tokens` and its indexes. A later change is a new entry.

use aster_forge_db::schema::verification_tokens as names;
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DatabaseBackend;

use super::ForgeTableEntry;
use super::ddl::{binary_key, index, timestamp};

pub(super) const NAME: &str = "m20261202_000200_verification_tokens";

pub(super) const ENTRY: ForgeTableEntry = ForgeTableEntry {
    name: NAME,
    table: names::TABLE,
    create,
    indexes,
};

fn string(column: &'static str, length: u32) -> ColumnDef {
    ColumnDef::new(Alias::new(column))
        .string_len(length)
        .not_null()
        .to_owned()
}

fn nullable(column: &'static str, length: u32) -> ColumnDef {
    ColumnDef::new(Alias::new(column))
        .string_len(length)
        .null()
        .to_owned()
}

fn create(backend: DatabaseBackend) -> TableCreateStatement {
    Table::create()
        .table(Alias::new(names::TABLE))
        .if_not_exists()
        .col(string(names::PURPOSE, 64))
        // Byte-exact: subjects differing only in case or accents are two owners.
        .col(binary_key(backend, names::SUBJECT, 191).not_null())
        .col(string(names::KIND, 8))
        .col(string(names::TOKEN_HASH, 64))
        .col(nullable(names::TARGET, 512))
        .col(nullable(names::BINDING, 512))
        .col(
            ColumnDef::new(Alias::new(names::ATTEMPTS_LEFT))
                .integer()
                .not_null(),
        )
        .col(string(names::ISSUE_ID, 32))
        .col(timestamp(backend, names::ISSUED_AT).not_null())
        .col(timestamp(backend, names::EXPIRES_AT).not_null())
        .col(timestamp(backend, names::CONSUMED_AT).null())
        .primary_key(
            Index::create()
                .col(Alias::new(names::PURPOSE))
                .col(Alias::new(names::SUBJECT)),
        )
        .to_owned()
}

fn indexes() -> Vec<(&'static str, IndexCreateStatement)> {
    vec![
        (
            names::TOKEN_HASH_INDEX,
            index(names::TOKEN_HASH_INDEX, names::TABLE, &[names::TOKEN_HASH]),
        ),
        (
            names::EXPIRES_AT_INDEX,
            index(names::EXPIRES_AT_INDEX, names::TABLE, &[names::EXPIRES_AT]),
        ),
    ]
}
