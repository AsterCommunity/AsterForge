//! Frozen: creates `aster_forge_external_auth_pending_flows` and its indexes. A later change is a new entry.

use aster_forge_db::schema::external_auth_pending_flows as names;
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DatabaseBackend;

use super::ForgeTableEntry;
use super::ddl::{binary_key, index, timestamp};

pub(super) const NAME: &str = "m20261202_000203_external_auth_pending_flows";

pub(super) const ENTRY: ForgeTableEntry = ForgeTableEntry {
    name: NAME,
    table: names::TABLE,
    create,
    indexes,
};

fn string(column: &'static str, length: u32) -> ColumnDef {
    ColumnDef::new(Alias::new(column))
        .string_len(length)
        .not_null()
        .to_owned()
}

fn nullable(column: &'static str, length: u32) -> ColumnDef {
    ColumnDef::new(Alias::new(column))
        .string_len(length)
        .null()
        .to_owned()
}

fn create(backend: DatabaseBackend) -> TableCreateStatement {
    Table::create()
        .table(Alias::new(names::TABLE))
        .if_not_exists()
        .col(string(names::FLOW_HASH, 64).primary_key().to_owned())
        .col(string(names::BROWSER_BINDING_HASH, 64))
        .col(binary_key(backend, names::PROVIDER_KEY, 191).not_null())
        .col(string(names::IDENTITY_NAMESPACE, 512))
        .col(string(names::SUBJECT, 512))
        .col(nullable(names::EMAIL, 320))
        .col(binary_key(backend, names::LINK_ACCOUNT, 191).null())
        .col(nullable(names::PROVIDER_EMAIL, 320))
        .col(nullable(names::DISPLAY_NAME, 255))
        .col(nullable(names::PREFERRED_USERNAME, 255))
        .col(string(names::RETURN_PATH, 2048))
        .col(timestamp(backend, names::CREATED_AT).not_null())
        .col(timestamp(backend, names::EXPIRES_AT).not_null())
        .col(timestamp(backend, names::CONSUMED_AT).null())
        .to_owned()
}

fn indexes() -> Vec<(&'static str, IndexCreateStatement)> {
    vec![(
        names::EXPIRES_AT_INDEX,
        index(names::EXPIRES_AT_INDEX, names::TABLE, &[names::EXPIRES_AT]),
    )]
}
