//! Frozen: creates `aster_forge_verification_cooldowns` and its indexes. A later change is a new entry.

use aster_forge_db::schema::verification_cooldowns as names;
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DatabaseBackend;

use super::ForgeTableEntry;
use super::ddl::{index, timestamp};

pub(super) const NAME: &str = "m20261202_000201_verification_cooldowns";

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

fn create(backend: DatabaseBackend) -> TableCreateStatement {
    Table::create()
        .table(Alias::new(names::TABLE))
        .if_not_exists()
        .col(string(names::PURPOSE, 64))
        .col(string(names::SUBJECT_DIGEST, 64))
        .col(timestamp(backend, names::AVAILABLE_AT).not_null())
        .col(string(names::HOLDER, 32))
        .primary_key(
            Index::create()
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
            names::TABLE,
            &[names::AVAILABLE_AT],
        ),
    )]
}
