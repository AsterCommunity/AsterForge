//! Frozen: creates `aster_forge_runtime_leases`. A later change is a new entry.

use aster_forge_db::schema::runtime_leases as names;
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DatabaseBackend;

use super::ForgeTableEntry;
use super::ddl::{binary_key, timestamp};

pub(super) const NAME: &str = "m20261202_000100_runtime_leases";

pub(super) const ENTRY: ForgeTableEntry = ForgeTableEntry {
    name: NAME,
    table: names::TABLE,
    create,
    indexes: Vec::new,
};

fn create(backend: DatabaseBackend) -> TableCreateStatement {
    Table::create()
        .table(Alias::new(names::TABLE))
        .if_not_exists()
        .col(binary_key(backend, names::ID, 191).not_null().primary_key())
        .col(
            ColumnDef::new(Alias::new(names::OWNER_ID))
                .string_len(191)
                .not_null(),
        )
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
