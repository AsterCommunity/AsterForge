//! Frozen: creates `aster_forge_auth_totp_factors`. A later change is a new entry.

use aster_forge_db_migration::ddl::{binary_key, timestamp};
use aster_forge_db_migration::{CreateForgeTable, ForgeForeignKey, ForgeTableName};
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DatabaseBackend;

use super::names;

/// The entry's persistent name, recorded as `com.astercosm.forge.auth.mfa/<NAME>`.
pub(super) const NAME: &str = "m20261203_000001_totp_factors";

pub(super) const ENTRY: CreateForgeTable =
    CreateForgeTable::new(NAME, ForgeTableName::new(names::TOTP_TABLE), create, &[])
        .foreign_keys(&[ACCOUNT_KEY]);

/// The factor belongs to an account; an account row is never deleted, so the key never blocks.
const ACCOUNT_KEY: ForgeForeignKey = ForgeForeignKey::new(
    names::TOTP_ACCOUNT_KEY,
    names::ACCOUNT_ID,
    ForgeTableName::new(crate::shared::ACCOUNTS_TABLE),
    "id",
);

fn create(backend: DatabaseBackend) -> TableCreateStatement {
    Table::create()
        .table(Alias::new(names::TOTP_TABLE))
        .if_not_exists()
        .col(
            ColumnDef::new(Alias::new(names::ACCOUNT_ID))
                .big_integer()
                .not_null()
                .primary_key(),
        )
        // The verification's fence (`WHERE secret_envelope = ?`): compared byte for byte.
        .col(binary_key(backend, names::SECRET_ENVELOPE, 512).null())
        .col(timestamp(backend, names::ENABLED_AT).null())
        .col(
            ColumnDef::new(Alias::new(names::LAST_USED_STEP))
                .big_integer()
                .null(),
        )
        // The confirmation's fence (`WHERE pending_envelope = ?`): compared byte for byte.
        .col(binary_key(backend, names::PENDING_ENVELOPE, 512).null())
        .col(timestamp(backend, names::PENDING_EXPIRES_AT).null())
        .col(timestamp(backend, names::UPDATED_AT).not_null())
        .to_owned()
}
