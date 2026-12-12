//! Frozen once released: creates `aster_forge_scheduled_task_events` and its indexes. A later
//! change is a new entry.

use aster_forge_db_migration::ddl::{binary_key, short_text, timestamp};
use aster_forge_db_migration::{CreateForgeTable, ForgeIndex, ForgeTableName};
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DatabaseBackend;

use super::names;

/// The entry's persistent name, recorded as `com.astercosm.forge.tasks/<NAME>`.
pub(super) const NAME: &str = "m20261212_000001_scheduled_task_events";

pub(super) const ENTRY: CreateForgeTable = CreateForgeTable::new(
    NAME,
    ForgeTableName::new(names::EVENTS_TABLE),
    create,
    &[
        ForgeIndex::new(
            names::EVENTS_NAMESPACE_INDEX,
            &[names::EVENT_NAMESPACE, names::EVENT_ID],
        ),
        ForgeIndex::new(
            names::EVENTS_FINISHED_INDEX,
            &[names::EVENT_NAMESPACE, names::EVENT_FINISHED_AT],
        ),
    ],
);

fn create(backend: DatabaseBackend) -> TableCreateStatement {
    Table::create()
        .table(Alias::new(names::EVENTS_TABLE))
        .if_not_exists()
        .col(
            ColumnDef::new(Alias::new(names::EVENT_ID))
                .big_integer()
                .not_null()
                .auto_increment()
                .primary_key(),
        )
        // Compared byte for byte, as the task table's namespace and name.
        .col(binary_key(backend, names::EVENT_NAMESPACE, names::NAMESPACE_WIDTH).not_null())
        .col(binary_key(backend, names::EVENT_TASK_NAME, names::NAME_WIDTH).not_null())
        .col(binary_key(backend, names::EVENT, 16).not_null())
        .col(timestamp(backend, names::EVENT_STARTED_AT).not_null())
        .col(timestamp(backend, names::EVENT_FINISHED_AT).not_null())
        .col(short_text(names::EVENT_SUMMARY, names::OPERATOR_TEXT_WIDTH).null())
        .col(short_text(names::EVENT_ERROR_CODE, names::ERROR_CODE_WIDTH).null())
        .col(short_text(names::EVENT_ERROR, names::OPERATOR_TEXT_WIDTH).null())
        .col(
            ColumnDef::new(Alias::new(names::EVENT_FAILURES))
                .integer()
                .null(),
        )
        .to_owned()
}
