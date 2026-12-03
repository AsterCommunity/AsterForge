//! Frozen: creates `aster_forge_scheduled_tasks` and its indexes. A later change is a new entry.

use aster_forge_db_migration::CreateForgeTable;
use aster_forge_db_migration::ddl::{binary_key, index, timestamp};
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DatabaseBackend;

use super::names;

pub(super) const NAME: &str = "m20261204_000001_scheduled_tasks";

pub(super) const ENTRY: CreateForgeTable =
    CreateForgeTable::new(NAME, names::TABLE, create, indexes);

fn create(backend: DatabaseBackend) -> TableCreateStatement {
    Table::create()
        .table(Alias::new(names::TABLE))
        .if_not_exists()
        .col(binary_key(backend, names::ID, 191).not_null().primary_key())
        // The id is `<namespace>:<name>`: all three compare the same way, so the unique
        // (namespace, name) index never folds two distinct ids together. The widths are the
        // key's limits: a reverse-DNS namespace (128), a name (62), and both with the `:` (191).
        .col(binary_key(backend, names::NAMESPACE, 128).not_null())
        .col(binary_key(backend, names::NAME, 62).not_null())
        .col(
            ColumnDef::new(Alias::new(names::DISPLAY_NAME))
                .string_len(191)
                .not_null(),
        )
        .col(timestamp(backend, names::NEXT_RUN_AT).not_null())
        .col(
            ColumnDef::new(Alias::new(names::CLAIM_OWNER_ID))
                .string_len(191)
                .null(),
        )
        .col(timestamp(backend, names::CLAIM_EXPIRES_AT).null())
        .col(timestamp(backend, names::LAST_CLAIMED_AT).null())
        .col(timestamp(backend, names::LAST_FINISHED_AT).null())
        .col(timestamp(backend, names::CREATED_AT).not_null())
        .col(timestamp(backend, names::UPDATED_AT).not_null())
        .to_owned()
}

fn indexes() -> Vec<(&'static str, IndexCreateStatement)> {
    vec![
        (
            names::NAMESPACE_NAME_UNIQUE_INDEX,
            index(
                names::NAMESPACE_NAME_UNIQUE_INDEX,
                names::TABLE,
                &[names::NAMESPACE, names::NAME],
            )
            .unique()
            .to_owned(),
        ),
        (
            names::NEXT_RUN_INDEX,
            index(names::NEXT_RUN_INDEX, names::TABLE, &[names::NEXT_RUN_AT]),
        ),
    ]
}
