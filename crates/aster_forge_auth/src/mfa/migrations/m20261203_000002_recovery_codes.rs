//! Frozen: creates `aster_forge_auth_recovery_codes` and its unique index. A later change is a
//! new entry.

use aster_forge_db_migration::ddl::{binary_key, timestamp};
use aster_forge_db_migration::{CreateForgeTable, ForgeForeignKey, ForgeIndex, ForgeTableName};
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DatabaseBackend;

use super::names;

/// The entry's persistent name, recorded as `com.astercosm.forge.auth.mfa/<NAME>`.
pub(super) const NAME: &str = "m20261203_000002_recovery_codes";

pub(super) const ENTRY: CreateForgeTable = CreateForgeTable::new(
    NAME,
    ForgeTableName::new(names::RECOVERY_TABLE),
    create,
    &[ForgeIndex::new(
        names::RECOVERY_ACCOUNT_HASH_INDEX,
        &[names::ACCOUNT_ID, names::CODE_HASH],
    )
    .unique()],
)
.foreign_keys(&[ACCOUNT_KEY]);

/// The code belongs to an account (the unique index above leads with the column); an account row
/// is never deleted, so the key never blocks.
const ACCOUNT_KEY: ForgeForeignKey = ForgeForeignKey::new(
    names::RECOVERY_ACCOUNT_KEY,
    names::ACCOUNT_ID,
    ForgeTableName::new(crate::shared::ACCOUNTS_TABLE),
    "id",
);

fn create(backend: DatabaseBackend) -> TableCreateStatement {
    Table::create()
        .table(Alias::new(names::RECOVERY_TABLE))
        .if_not_exists()
        .col(
            ColumnDef::new(Alias::new(names::ID))
                .big_integer()
                .not_null()
                .auto_increment()
                .primary_key(),
        )
        .col(
            ColumnDef::new(Alias::new(names::ACCOUNT_ID))
                .big_integer()
                .not_null(),
        )
        // Unique per account and looked up by equality: compared byte for byte.
        .col(binary_key(backend, names::CODE_HASH, 64).not_null())
        .col(timestamp(backend, names::USED_AT).null())
        .col(timestamp(backend, names::CREATED_AT).not_null())
        .to_owned()
}
