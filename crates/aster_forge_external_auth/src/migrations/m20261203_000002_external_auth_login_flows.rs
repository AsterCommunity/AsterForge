//! Frozen: creates `aster_forge_external_auth_login_flows` and its index. A later change is a new
//! entry.

use aster_forge_db_migration::CreateForgeTable;
use aster_forge_db_migration::ddl::{binary_key, index, timestamp};
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DatabaseBackend;

use super::names::login_flows as names;

/// The entry's persistent name, recorded as `com.astercosm.forge.external_auth/<NAME>`.
pub(super) const NAME: &str = "m20261203_000002_external_auth_login_flows";

pub(super) const ENTRY: CreateForgeTable =
    CreateForgeTable::new(NAME, names::TABLE, create, indexes);

fn create(backend: DatabaseBackend) -> TableCreateStatement {
    Table::create()
        .table(Alias::new(names::TABLE))
        .if_not_exists()
        // Compared columns compare byte for byte.
        .col(
            binary_key(backend, names::STATE_HASH, 64)
                .not_null()
                .primary_key(),
        )
        .col(binary_key(backend, names::BROWSER_BINDING_HASH, 64).not_null())
        .col(
            ColumnDef::new(Alias::new(names::PROVIDER_ID))
                .big_integer()
                .not_null(),
        )
        .col(
            ColumnDef::new(Alias::new(names::NONCE))
                .string_len(512)
                .null(),
        )
        .col(
            ColumnDef::new(Alias::new(names::PKCE_VERIFIER))
                .string_len(256)
                .null(),
        )
        .col(
            ColumnDef::new(Alias::new(names::REDIRECT_URI))
                .string_len(2048)
                .not_null(),
        )
        .col(
            ColumnDef::new(Alias::new(names::RETURN_PATH))
                .string_len(2048)
                .not_null(),
        )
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
