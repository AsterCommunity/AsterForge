//! Frozen: creates `aster_forge_external_auth_identities` and its indexes. A later change is a new entry.

use aster_forge_db::schema::external_auth_identities as names;
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DatabaseBackend;

use super::ForgeTableEntry;
use super::ddl::{binary_key, index, timestamp};

pub(super) const NAME: &str = "m20261202_000204_external_auth_identities";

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
        // The key is a hash of (namespace, subject): identities differing only in case or
        // accents are distinct whatever the backend's collation.
        .col(string(names::IDENTITY_HASH, 64).primary_key().to_owned())
        .col(binary_key(backend, names::ACCOUNT, 191).not_null())
        .col(binary_key(backend, names::PROVIDER_KEY, 191).not_null())
        .col(string(names::IDENTITY_NAMESPACE, 512))
        .col(string(names::SUBJECT, 512))
        .col(nullable(names::EMAIL_SNAPSHOT, 320))
        .col(nullable(names::DISPLAY_NAME_SNAPSHOT, 255))
        .col(timestamp(backend, names::CREATED_AT).not_null())
        .col(timestamp(backend, names::UPDATED_AT).not_null())
        .col(timestamp(backend, names::LAST_LOGIN_AT).null())
        .to_owned()
}

fn indexes() -> Vec<(&'static str, IndexCreateStatement)> {
    vec![(
        names::ACCOUNT_INDEX,
        index(names::ACCOUNT_INDEX, names::TABLE, &[names::ACCOUNT]),
    )]
}
