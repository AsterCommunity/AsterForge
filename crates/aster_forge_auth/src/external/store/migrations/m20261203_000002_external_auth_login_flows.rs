//! Frozen: creates `aster_forge_external_auth_login_flows` and its index. A later change is a new
//! entry.

use aster_forge_db_migration::ddl::{binary_key, short_text, timestamp};
use aster_forge_db_migration::{CreateForgeTable, ForgeIndex, ForgeTableName};
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DatabaseBackend;

use super::names::login_flows as names;

/// The entry's persistent name, recorded as `com.astercosm.forge.external_auth/<NAME>`.
pub(super) const NAME: &str = "m20261203_000002_external_auth_login_flows";

pub(super) const ENTRY: CreateForgeTable = CreateForgeTable::new(
    NAME,
    ForgeTableName::new(names::TABLE),
    create,
    &[ForgeIndex::new(
        names::EXPIRES_AT_INDEX,
        &[names::EXPIRES_AT],
    )],
);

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
        .col(short_text(names::NONCE, 512).null())
        .col(short_text(names::PKCE_VERIFIER, 256).null())
        .col(short_text(names::REDIRECT_URI, 2048).not_null())
        .col(short_text(names::RETURN_PATH, 2048).not_null())
        .col(timestamp(backend, names::CREATED_AT).not_null())
        .col(timestamp(backend, names::EXPIRES_AT).not_null())
        .col(timestamp(backend, names::CONSUMED_AT).null())
        .to_owned()
}
