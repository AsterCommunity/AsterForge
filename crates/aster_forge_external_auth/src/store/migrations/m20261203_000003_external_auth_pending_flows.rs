//! Frozen: creates `aster_forge_external_auth_pending_flows` and its index. A later change is a
//! new entry.

use aster_forge_db_migration::ddl::{binary_key, timestamp};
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
        .col(
            ColumnDef::new(Alias::new(names::IDENTITY_NAMESPACE))
                .string_len(512)
                .not_null(),
        )
        .col(
            ColumnDef::new(Alias::new(names::SUBJECT))
                .string_len(255)
                .not_null(),
        )
        .col(
            ColumnDef::new(Alias::new(names::PROVIDER_EMAIL))
                .string_len(255)
                .null(),
        )
        .col(
            ColumnDef::new(Alias::new(names::DISPLAY_NAME))
                .string_len(255)
                .null(),
        )
        .col(
            ColumnDef::new(Alias::new(names::PREFERRED_USERNAME))
                .string_len(255)
                .null(),
        )
        // The claim id of the identity (K9), so a later step sees a preparation made meanwhile.
        .col(
            ColumnDef::new(Alias::new(names::CLAIM_ID_KIND))
                .small_integer()
                .null(),
        )
        .col(
            ColumnDef::new(Alias::new(names::CLAIM_ISSUER))
                .string_len(512)
                .null(),
        )
        .col(
            ColumnDef::new(Alias::new(names::CLAIM_EXTERNAL_ID))
                .string_len(255)
                .null(),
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
