//! Frozen: creates `aster_forge_audit_logs` and its indexes. A later change is a new entry.

use aster_forge_db::schema::audit_logs as names;
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DatabaseBackend;

use super::ForgeTableEntry;
use super::ddl::{binary_key, index, timestamp};

pub(super) const NAME: &str = "m20261202_000103_audit_logs";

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
        .col(timestamp(backend, names::CREATED_AT).not_null())
        .col(binary_key(backend, names::CORRELATION_ID, 64).null())
        .to_owned()
}

fn indexes() -> Vec<(&'static str, IndexCreateStatement)> {
    let table = names::TABLE;
    vec![
        (
            names::CREATED_AT_INDEX,
            index(names::CREATED_AT_INDEX, table, &[names::CREATED_AT]),
        ),
        (
            names::ACTION_INDEX,
            index(names::ACTION_INDEX, table, &[names::ACTION]),
        ),
        (
            names::USER_ID_INDEX,
            index(names::USER_ID_INDEX, table, &[names::USER_ID]),
        ),
        (
            names::ACTION_CREATED_USER_INDEX,
            index(
                names::ACTION_CREATED_USER_INDEX,
                table,
                &[names::ACTION, names::CREATED_AT, names::USER_ID],
            ),
        ),
        (
            names::CREATED_ID_INDEX,
            index(
                names::CREATED_ID_INDEX,
                table,
                &[names::CREATED_AT, names::ID],
            ),
        ),
        (
            names::USER_CREATED_ID_INDEX,
            index(
                names::USER_CREATED_ID_INDEX,
                table,
                &[names::USER_ID, names::CREATED_AT, names::ID],
            ),
        ),
        (
            names::ACTION_CREATED_ID_INDEX,
            index(
                names::ACTION_CREATED_ID_INDEX,
                table,
                &[names::ACTION, names::CREATED_AT, names::ID],
            ),
        ),
        (
            names::ENTITY_TYPE_CREATED_ID_INDEX,
            index(
                names::ENTITY_TYPE_CREATED_ID_INDEX,
                table,
                &[names::ENTITY_TYPE, names::CREATED_AT, names::ID],
            ),
        ),
        (
            names::CORRELATION_CREATED_ID_INDEX,
            index(
                names::CORRELATION_CREATED_ID_INDEX,
                table,
                &[names::CORRELATION_ID, names::CREATED_AT, names::ID],
            ),
        ),
    ]
}
