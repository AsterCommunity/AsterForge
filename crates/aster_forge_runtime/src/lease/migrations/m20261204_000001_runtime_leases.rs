//! Frozen: creates `aster_forge_runtime_leases`. A later change is a new entry.

use aster_forge_db_migration::ddl::{binary_key, timestamp};
use aster_forge_db_migration::{CreateForgeTable, ForgeTableName};
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DatabaseBackend;

use super::names;

pub(super) const NAME: &str = "m20261204_000001_runtime_leases";

pub(super) const ENTRY: CreateForgeTable =
    CreateForgeTable::new(NAME, ForgeTableName::new(names::TABLE), create, &[]);

fn create(backend: DatabaseBackend) -> TableCreateStatement {
    Table::create()
        .table(Alias::new(names::TABLE))
        .if_not_exists()
        .col(binary_key(backend, names::ID, 191).not_null().primary_key())
        // Owner ids are compared in the takeover and fence conditions: byte for byte, like the
        // lease id, so owners differing only in case never match on MySQL.
        .col(binary_key(backend, names::OWNER_ID, 191).not_null())
        .col(timestamp(backend, names::EXPIRES_AT).not_null())
        .col(timestamp(backend, names::LAST_RENEWED_AT).not_null())
        .col(timestamp(backend, names::CREATED_AT).not_null())
        .col(timestamp(backend, names::UPDATED_AT).not_null())
        .col(
            ColumnDef::new(Alias::new(names::GENERATION))
                .big_integer()
                .not_null()
                .default(0),
        )
        .to_owned()
}
