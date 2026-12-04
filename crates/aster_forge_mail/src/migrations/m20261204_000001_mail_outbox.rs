//! Frozen: creates `aster_forge_mail_outbox` and its indexes. A later change is a new entry.

use aster_forge_db_migration::CreateForgeTable;
use aster_forge_db_migration::ddl::{binary_key, index, timestamp};
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DatabaseBackend;

use super::names;

pub(super) const NAME: &str = "m20261204_000001_mail_outbox";

pub(super) const ENTRY: CreateForgeTable =
    CreateForgeTable::new(NAME, names::TABLE, create, indexes);

fn create(backend: DatabaseBackend) -> TableCreateStatement {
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
            ColumnDef::new(Alias::new(names::TEMPLATE_CODE))
                .string_len(64)
                .not_null(),
        )
        .col(
            ColumnDef::new(Alias::new(names::TO_ADDRESS))
                .string_len(255)
                .not_null(),
        )
        .col(
            ColumnDef::new(Alias::new(names::TO_NAME))
                .string_len(255)
                .null(),
        )
        .col(
            ColumnDef::new(Alias::new(names::PAYLOAD_JSON))
                .text()
                .not_null(),
        )
        .col(
            ColumnDef::new(Alias::new(names::STATUS))
                .string_len(16)
                .not_null(),
        )
        .col(
            ColumnDef::new(Alias::new(names::ATTEMPT_COUNT))
                .integer()
                .not_null()
                .default(0),
        )
        .col(timestamp(backend, names::NEXT_ATTEMPT_AT).not_null())
        .col(timestamp(backend, names::PROCESSING_STARTED_AT).null())
        // Each claim's own deadline, from the claimant's takeover window (#239).
        .col(timestamp(backend, names::CLAIM_STALE_AT).null())
        .col(timestamp(backend, names::SENT_AT).null())
        .col(ColumnDef::new(Alias::new(names::LAST_ERROR)).text().null())
        .col(timestamp(backend, names::CREATED_AT).not_null())
        .col(timestamp(backend, names::UPDATED_AT).not_null())
        .col(
            ColumnDef::new(Alias::new(names::STATE_VERSION))
                .big_integer()
                .not_null()
                .default(0),
        )
        // `aster_forge_utils::id::RuntimeId::BYTES`; operators only, never a fence (#239).
        .col(binary_key(backend, names::CLAIMED_BY, 40).null())
        .to_owned()
}

fn indexes() -> Vec<(&'static str, IndexCreateStatement)> {
    vec![
        (
            names::IDEMPOTENCY_KEY_INDEX,
            index(
                names::IDEMPOTENCY_KEY_INDEX,
                names::TABLE,
                &[names::IDEMPOTENCY_KEY],
            )
            .unique()
            .to_owned(),
        ),
        (
            names::DUE_INDEX,
            index(
                names::DUE_INDEX,
                names::TABLE,
                &[names::STATUS, names::NEXT_ATTEMPT_AT, names::CREATED_AT],
            ),
        ),
        (
            names::PROCESSING_INDEX,
            index(
                names::PROCESSING_INDEX,
                names::TABLE,
                &[names::STATUS, names::CLAIM_STALE_AT, names::CREATED_AT],
            ),
        ),
        (
            names::SENT_AT_INDEX,
            index(names::SENT_AT_INDEX, names::TABLE, &[names::SENT_AT]),
        ),
    ]
}
