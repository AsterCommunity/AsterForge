//! Frozen: creates `aster_forge_system_config_lock`, the singleton lock row that serializes
//! dependency-validated configuration writes. A later change is a new entry.

use aster_forge_db_migration::ddl::binary_key;
use aster_forge_db_migration::{CreateForgeTable, ForgeIndex, ForgeTableName};
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DatabaseBackend;

use super::names;

pub(super) const NAME: &str = "m20261223_000001_system_config_lock";

pub(super) const ENTRY: CreateForgeTable = CreateForgeTable::new(
    NAME,
    ForgeTableName::new(names::LOCK_TABLE),
    create,
    &[ForgeIndex::new(names::LOCK_NAME_UNIQUE_INDEX, &[names::LOCK_NAME]).unique()],
);

fn create(backend: DatabaseBackend) -> TableCreateStatement {
    Table::create()
        .table(Alias::new(names::LOCK_TABLE))
        .if_not_exists()
        .col(
            ColumnDef::new(Alias::new(names::LOCK_ID))
                .big_integer()
                .not_null()
                .auto_increment()
                .primary_key(),
        )
        .col(binary_key(backend, names::LOCK_NAME, 128).not_null())
        .to_owned()
}
