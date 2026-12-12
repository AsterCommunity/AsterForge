//! Frozen: creates `aster_forge_external_auth_pending_flows` and its index. A later change is a
//! new entry.

use aster_forge_db_migration::ddl::{binary_key, short_text, timestamp};
use aster_forge_db_migration::{CreateForgeTable, ForgeIndex, ForgeTableName};
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DatabaseBackend;

use super::names::pending_flows as names;

/// The entry's persistent name, recorded as `com.astercosm.forge.external_auth/<NAME>`.
pub(super) const NAME: &str = "m20261203_000003_external_auth_pending_flows";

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
            binary_key(backend, names::FLOW_HASH, 64)
                .not_null()
                .primary_key(),
        )
        .col(binary_key(backend, names::BROWSER_BINDING_HASH, 64).not_null())
        .col(
            ColumnDef::new(Alias::new(names::PROVIDER_ID))
                .big_integer()
                .not_null(),
        )
        .col(binary_key(backend, names::IDENTITY_NAMESPACE, 512).not_null())
        .col(short_text(names::SUBJECT, 255).not_null())
        .col(short_text(names::PROVIDER_EMAIL, 255).null())
        .col(short_text(names::DISPLAY_NAME, 255).null())
        .col(short_text(names::PREFERRED_USERNAME, 255).null())
        .col(short_text(names::RETURN_PATH, 2048).not_null())
        .col(timestamp(backend, names::CREATED_AT).not_null())
        .col(timestamp(backend, names::EXPIRES_AT).not_null())
        .col(timestamp(backend, names::CONSUMED_AT).null())
        .to_owned()
}
