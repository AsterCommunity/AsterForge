//! Frozen: creates `aster_forge_system_config` and its indexes. A later change is a new entry.

use aster_forge_db_migration::ddl::{binary_key, short_text, timestamp};
use aster_forge_db_migration::{CreateForgeTable, ForgeIndex, ForgeTableName};
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DatabaseBackend;

use super::names;

pub(super) const NAME: &str = "m20261204_000001_system_config";

pub(super) const ENTRY: CreateForgeTable = CreateForgeTable::new(
    NAME,
    ForgeTableName::new(names::TABLE),
    create,
    &[ForgeIndex::new(names::KEY_UNIQUE_INDEX, &[names::KEY]).unique()],
);

fn create(backend: DatabaseBackend) -> TableCreateStatement {
    let string =
        |column: &'static str, length: u32| short_text(column, length).not_null().to_owned();
    Table::create()
        .table(Alias::new(names::TABLE))
        .if_not_exists()
        .col(
            ColumnDef::new(Alias::new(names::ID))
                .big_integer()
                .not_null()
                .auto_increment()
                .primary_key(),
        )
        .col(binary_key(backend, names::KEY, 128).not_null())
        .col(value_column())
        .col(string(names::VALUE_TYPE, 32).default("string").to_owned())
        .col(
            ColumnDef::new(Alias::new(names::REQUIRES_RESTART))
                .boolean()
                .not_null()
                .default(false),
        )
        .col(
            ColumnDef::new(Alias::new(names::IS_SENSITIVE))
                .boolean()
                .not_null()
                .default(false),
        )
        .col(string(names::SOURCE, 16).default("system").to_owned())
        .col(string(names::VISIBILITY, 16).default("private").to_owned())
        .col(string(names::NAMESPACE, 64).default("").to_owned())
        .col(string(names::CATEGORY, 64))
        .col(string(names::DESCRIPTION, 512))
        .col(timestamp(backend, names::UPDATED_AT).not_null())
        .col(
            ColumnDef::new(Alias::new(names::UPDATED_BY))
                .big_integer()
                .null(),
        )
        .to_owned()
}

/// The `value` column: `text`, which the store's 65,535-byte cap fits on every backend.
#[expect(
    clippy::disallowed_methods,
    reason = "the value stays `text`: the store refuses one over SYSTEM_CONFIG_VALUE_MAX_BYTES (65,535) before it is written, which `text` holds on MySQL (#713)"
)]
fn value_column() -> ColumnDef {
    ColumnDef::new(Alias::new(names::VALUE))
        .text()
        .not_null()
        .to_owned()
}
