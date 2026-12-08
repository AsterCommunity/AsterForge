//! Frozen: creates `aster_forge_audit_logs` and its indexes. A later change is a new entry.

use aster_forge_db_migration::ddl::{binary_key, timestamp};
use aster_forge_db_migration::{CreateForgeTable, ForgeIndex, ForgeTableName};
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DatabaseBackend;

use super::names;

/// The entry's persistent name, recorded as `com.astercosm.forge.audit/<NAME>`.
pub(super) const NAME: &str = "m20261204_000001_audit_logs";

pub(super) const ENTRY: CreateForgeTable = CreateForgeTable::new(
    NAME,
    ForgeTableName::new(names::TABLE),
    create,
    &[
        ForgeIndex::new(names::IDEMPOTENCY_KEY_INDEX, &[names::IDEMPOTENCY_KEY]).unique(),
        ForgeIndex::new(names::CREATED_AT_INDEX, &[names::CREATED_AT]),
        ForgeIndex::new(names::ACTION_INDEX, &[names::ACTION]),
        ForgeIndex::new(names::USER_ID_INDEX, &[names::USER_ID]),
        ForgeIndex::new(
            names::ACTION_CREATED_USER_INDEX,
            &[names::ACTION, names::CREATED_AT, names::USER_ID],
        ),
        ForgeIndex::new(names::CREATED_ID_INDEX, &[names::CREATED_AT, names::ID]),
        ForgeIndex::new(
            names::USER_CREATED_ID_INDEX,
            &[names::USER_ID, names::CREATED_AT, names::ID],
        ),
        ForgeIndex::new(
            names::ACTION_CREATED_ID_INDEX,
            &[names::ACTION, names::CREATED_AT, names::ID],
        ),
        ForgeIndex::new(
            names::ENTITY_TYPE_CREATED_ID_INDEX,
            &[names::ENTITY_TYPE, names::CREATED_AT, names::ID],
        ),
    ],
);

pub(super) fn create(backend: DatabaseBackend) -> TableCreateStatement {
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
        // A retry with the same key finds the row instead of creating a second one (#232).
        .col(binary_key(backend, names::IDEMPOTENCY_KEY, 191).not_null())
        .col(
            ColumnDef::new(Alias::new(names::REQUEST_DIGEST))
                .binary_len(32)
                .not_null(),
        )
        .col(
            ColumnDef::new(Alias::new(names::USER_ID))
                .big_integer()
                .not_null()
                .default(0),
        )
        .col(
            ColumnDef::new(Alias::new(names::ACTION))
                .string_len(64)
                .not_null(),
        )
        .col(
            ColumnDef::new(Alias::new(names::ENTITY_TYPE))
                .string_len(64)
                .not_null(),
        )
        .col(
            ColumnDef::new(Alias::new(names::ENTITY_ID))
                .big_integer()
                .null(),
        )
        .col(
            ColumnDef::new(Alias::new(names::ENTITY_NAME))
                .string_len(255)
                .null(),
        )
        .col(ColumnDef::new(Alias::new(names::DETAILS)).text().null())
        .col(
            ColumnDef::new(Alias::new(names::IP_ADDRESS))
                .string_len(128)
                .null(),
        )
        .col(
            ColumnDef::new(Alias::new(names::USER_AGENT))
                .string_len(512)
                .null(),
        )
        .col(
            ColumnDef::new(Alias::new(names::TRUNCATED))
                .string_len(255)
                .null(),
        )
        .col(timestamp(backend, names::CREATED_AT).not_null())
        .to_owned()
}
