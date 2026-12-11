//! Frozen once released: creates `aster_forge_task_lanes`. A later change is a new entry.

use aster_forge_db_migration::ddl::binary_key;
use aster_forge_db_migration::{CreateForgeTable, ForgeTableName};
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DatabaseBackend;

use super::names;

/// The entry's persistent name, recorded as `com.astercosm.forge.tasks/<NAME>`.
pub(in crate::migrations) const NAME: &str = "m20261211_000002_task_lanes";

pub(in crate::migrations) const ENTRY: CreateForgeTable = CreateForgeTable::new(
    NAME,
    ForgeTableName::new(names::LANES_TABLE),
    create,
    &[],
);

fn create(backend: DatabaseBackend) -> TableCreateStatement {
    Table::create()
        .table(Alias::new(names::LANES_TABLE))
        .if_not_exists()
        .col(binary_key(backend, names::LANE_NAMESPACE, names::NAMESPACE_WIDTH).not_null())
        .col(binary_key(backend, names::LANE, names::NAME_WIDTH).not_null())
        .primary_key(
            Index::create()
                .name(names::LANES_PRIMARY_KEY)
                .col(Alias::new(names::LANE_NAMESPACE))
                .col(Alias::new(names::LANE)),
        )
        .to_owned()
}
