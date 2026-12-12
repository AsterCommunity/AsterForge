//! Frozen once released: creates `aster_forge_tasks` and its indexes. A later change is a new
//! entry.

use aster_forge_db_migration::ddl::{binary_key, large_text, short_text, timestamp};
use aster_forge_db_migration::{CreateForgeTable, ForgeIndex, ForgeTableName};
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DatabaseBackend;

use super::names;

/// The entry's persistent name, recorded as `com.astercosm.forge.tasks/<NAME>`.
pub(in crate::migrations) const NAME: &str = "m20261211_000001_tasks";

pub(in crate::migrations) const ENTRY: CreateForgeTable = CreateForgeTable::new(
    NAME,
    ForgeTableName::new(names::TABLE),
    create,
    &[
        ForgeIndex::new(
            names::DUE_INDEX,
            &[names::NAMESPACE, names::STATUS, names::NEXT_RUN_AT],
        ),
        ForgeIndex::new(
            names::LEASE_INDEX,
            &[names::NAMESPACE, names::STATUS, names::LEASE_EXPIRES_AT],
        ),
        ForgeIndex::new(
            names::TARGET_INDEX,
            &[names::NAMESPACE, names::KIND, names::TARGET, names::ID],
        ),
        ForgeIndex::new(
            names::SUBJECT_INDEX,
            &[names::NAMESPACE, names::SUBJECT, names::ID],
        ),
        ForgeIndex::new(
            names::FINISHED_INDEX,
            &[names::NAMESPACE, names::FINISHED_AT],
        ),
        ForgeIndex::new(
            names::QUARANTINED_INDEX,
            &[names::NAMESPACE, names::QUARANTINED_AT],
        ),
        ForgeIndex::new(
            names::DEDUPE_UNIQUE_INDEX,
            &[names::NAMESPACE, names::DEDUPE_KEY],
        )
        .unique(),
    ],
);

fn create(backend: DatabaseBackend) -> TableCreateStatement {
    let big = |column: &'static str| {
        ColumnDef::new(Alias::new(column))
            .big_integer()
            .not_null()
            .to_owned()
    };
    Table::create()
        .table(Alias::new(names::TABLE))
        .if_not_exists()
        // Imported product ids are kept: product tables and the scratch directories key on them.
        .col(
            ColumnDef::new(Alias::new(names::ID))
                .big_integer()
                .not_null()
                .auto_increment()
                .primary_key(),
        )
        // Every compared column compares byte for byte: `MySQL`'s default collation would fold
        // case and pad trailing spaces, merging distinct kinds, targets or keys.
        .col(binary_key(backend, names::NAMESPACE, names::NAMESPACE_WIDTH).not_null())
        .col(binary_key(backend, names::KIND, names::NAME_WIDTH).not_null())
        .col(binary_key(backend, names::STATUS, 16).not_null())
        .col(short_text(names::DISPLAY_NAME, names::DISPLAY_NAME_WIDTH).not_null())
        .col(binary_key(backend, names::TARGET, names::KEY_WIDTH).null())
        .col(binary_key(backend, names::DEDUPE_KEY, names::KEY_WIDTH).null())
        .col(binary_key(backend, names::SUBJECT, names::KEY_WIDTH).null())
        // The JSON the store writes whole: up to `TASK_JSON_MAX_BYTES` each, so `mediumtext` on
        // `MySQL`, whose `text` holds 65,535 bytes.
        .col(large_text(backend, names::PAYLOAD_JSON).not_null())
        .col(large_text(backend, names::RESULT_JSON).null())
        .col(large_text(backend, names::STATE_JSON).null())
        .col(large_text(backend, names::STEPS_JSON).null())
        .col(big(names::PROGRESS_CURRENT))
        .col(big(names::PROGRESS_TOTAL))
        .col(short_text(names::STATUS_TEXT, names::STATUS_TEXT_WIDTH).null())
        .col(
            ColumnDef::new(Alias::new(names::ATTEMPT_COUNT))
                .integer()
                .not_null(),
        )
        .col(timestamp(backend, names::NEXT_RUN_AT).not_null())
        .col(big(names::PROCESSING_TOKEN))
        .col(timestamp(backend, names::LEASE_EXPIRES_AT).null())
        .col(timestamp(backend, names::LAST_HEARTBEAT_AT).null())
        .col(timestamp(backend, names::PROCESSING_STARTED_AT).null())
        .col(binary_key(backend, names::CLAIMED_BY, names::CLAIMED_BY_WIDTH).null())
        .col(timestamp(backend, names::STARTED_AT).null())
        .col(timestamp(backend, names::FINISHED_AT).null())
        .col(short_text(names::ERROR_CODE, names::ERROR_CODE_WIDTH).null())
        // Free text up to `LAST_ERROR_MAX_BYTES` (the store cuts it there, at a character).
        .col(large_text(backend, names::LAST_ERROR).null())
        .col(binary_key(backend, names::FAILURE_RETRY, 8).null())
        .col(timestamp(backend, names::CREATED_AT).not_null())
        .col(timestamp(backend, names::UPDATED_AT).not_null())
        // Set alone, by id, when the row cannot be read: no other column needs to decode.
        .col(timestamp(backend, names::QUARANTINED_AT).null())
        .col(binary_key(backend, names::QUARANTINED_FOR, 16).null())
        .to_owned()
}
