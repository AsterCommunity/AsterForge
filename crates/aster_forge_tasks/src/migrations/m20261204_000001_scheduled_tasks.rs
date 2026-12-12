//! Frozen once released: creates `aster_forge_scheduled_tasks` and its indexes. A later change is
//! a new entry.

use aster_forge_db_migration::ddl::{binary_key, short_text, timestamp};
use aster_forge_db_migration::{CreateForgeTable, ForgeIndex, ForgeTableName};
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DatabaseBackend;

use super::names;

pub(super) const NAME: &str = "m20261204_000001_scheduled_tasks";

pub(super) const ENTRY: CreateForgeTable = CreateForgeTable::new(
    NAME,
    ForgeTableName::new(names::TABLE),
    create,
    &[
        ForgeIndex::new(
            names::NAMESPACE_NAME_UNIQUE_INDEX,
            &[names::NAMESPACE, names::NAME],
        )
        .unique(),
        ForgeIndex::new(names::NEXT_RUN_INDEX, &[names::NEXT_RUN_AT]),
    ],
);

fn create(backend: DatabaseBackend) -> TableCreateStatement {
    Table::create()
        .table(Alias::new(names::TABLE))
        .if_not_exists()
        .col(
            binary_key(backend, names::ID, names::ID_WIDTH)
                .not_null()
                .primary_key(),
        )
        // The id is `<namespace>:<name>`: all three compare the same way, so the unique
        // (namespace, name) index never folds two distinct ids together. The widths are the
        // key's limits: a reverse-DNS namespace, a name, and both with the `:`.
        .col(binary_key(backend, names::NAMESPACE, names::NAMESPACE_WIDTH).not_null())
        .col(binary_key(backend, names::NAME, names::NAME_WIDTH).not_null())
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
        // The run status (#695): written only by a completion, under the claim's fence. The
        // default is the healthy count a legacy import leaves (it copies the catalog only).
        .col(
            ColumnDef::new(Alias::new(names::CONSECUTIVE_FAILURES))
                .integer()
                .not_null()
                .default(0),
        )
        .col(timestamp(backend, names::FAILING_SINCE).null())
        .col(short_text(names::LAST_ERROR_CODE, names::ERROR_CODE_WIDTH).null())
        .col(short_text(names::LAST_ERROR, names::OPERATOR_TEXT_WIDTH).null())
        .col(timestamp(backend, names::LAST_WORKED_AT).null())
        .col(short_text(names::LAST_SUMMARY, names::OPERATOR_TEXT_WIDTH).null())
        .col(timestamp(backend, names::CREATED_AT).not_null())
        .col(timestamp(backend, names::UPDATED_AT).not_null())
        .to_owned()
}
