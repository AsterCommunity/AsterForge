//! Frozen: creates `aster_forge_mail_outbox` and its indexes. A later change is a new entry.

use aster_forge_db::schema::mail_outbox as names;
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DatabaseBackend;

use super::ForgeTableEntry;
use super::ddl::{binary_key, index, timestamp};

pub(super) const NAME: &str = "m20261202_000102_mail_outbox";

pub(super) const ENTRY: ForgeTableEntry = ForgeTableEntry {
    name: NAME,
    table: names::TABLE,
    create,
    indexes,
};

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
        .col(timestamp(backend, names::SENT_AT).null())
        .col(ColumnDef::new(Alias::new(names::LAST_ERROR)).text().null())
        .col(timestamp(backend, names::CREATED_AT).not_null())
        .col(timestamp(backend, names::UPDATED_AT).not_null())
        .col(binary_key(backend, names::SUPERSEDE_KEY, 64).null())
        .col(binary_key(backend, names::CORRELATION_ID, 64).null())
        .col(binary_key(backend, names::CLAIM_TOKEN, 36).null())
        .to_owned()
}

fn indexes() -> Vec<(&'static str, IndexCreateStatement)> {
    vec![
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
                &[
                    names::STATUS,
                    names::PROCESSING_STARTED_AT,
                    names::CREATED_AT,
                ],
            ),
        ),
        (
            names::SENT_AT_INDEX,
            index(names::SENT_AT_INDEX, names::TABLE, &[names::SENT_AT]),
        ),
        (
            names::SUPERSEDE_INDEX,
            index(
                names::SUPERSEDE_INDEX,
                names::TABLE,
                &[names::SUPERSEDE_KEY, names::ID],
            ),
        ),
    ]
}
