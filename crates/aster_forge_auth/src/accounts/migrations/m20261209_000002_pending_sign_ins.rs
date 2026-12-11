//! Frozen: creates `aster_forge_auth_pending_sign_ins` and its indexes. A later change is a new
//! entry.

use aster_forge_db_migration::ddl::{binary_key, timestamp};
use aster_forge_db_migration::{CreateForgeTable, ForgeForeignKey, ForgeIndex, ForgeTableName};
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DatabaseBackend;

use super::names;

/// The entry's persistent name, recorded as `com.astercosm.forge.auth.accounts/<NAME>`.
pub(crate) const NAME: &str = "m20261209_000002_pending_sign_ins";

pub(crate) const ENTRY: CreateForgeTable = CreateForgeTable::new(
    NAME,
    ForgeTableName::new(names::PENDING_TABLE),
    create,
    &[
        ForgeIndex::new(
            names::PENDING_TOKEN_HASH_INDEX,
            &[names::PENDING_TOKEN_HASH],
        )
        .unique(),
        ForgeIndex::new(
            names::PENDING_ACCOUNT_INDEX,
            &[names::PENDING_ACCOUNT_ID, names::PENDING_CREATED_AT],
        ),
        ForgeIndex::new(names::PENDING_EXPIRY_INDEX, &[names::PENDING_EXPIRES_AT]),
    ],
)
.foreign_keys(&[ACCOUNT_KEY]);

/// A pending sign-in belongs to an account; an account row is never deleted, so the key never
/// blocks.
const ACCOUNT_KEY: ForgeForeignKey = ForgeForeignKey::new(
    names::PENDING_ACCOUNT_KEY,
    names::PENDING_ACCOUNT_ID,
    ForgeTableName::new(crate::ACCOUNTS_TABLE),
    "id",
);

fn create(backend: DatabaseBackend) -> TableCreateStatement {
    Table::create()
        .table(Alias::new(names::PENDING_TABLE))
        .if_not_exists()
        .col(
            binary_key(backend, names::PENDING_ID, 64)
                .not_null()
                .primary_key(),
        )
        .col(binary_key(backend, names::PENDING_TOKEN_HASH, 64).not_null())
        .col(
            ColumnDef::new(Alias::new(names::PENDING_ACCOUNT_ID))
                .big_integer()
                .not_null(),
        )
        .col(
            ColumnDef::new(Alias::new(names::PENDING_SESSION_VERSION))
                .big_integer()
                .not_null(),
        )
        .col(timestamp(backend, names::PENDING_CREATED_AT).not_null())
        .col(timestamp(backend, names::PENDING_EXPIRES_AT).not_null())
        // Whether the first factor was a password reset's: the session it completes into is the
        // reset's.
        .col(
            ColumnDef::new(Alias::new(names::PENDING_OPENED_BY_RESET))
                .boolean()
                .not_null()
                .default(false),
        )
        .to_owned()
}
