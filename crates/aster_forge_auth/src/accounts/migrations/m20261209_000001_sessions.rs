//! Frozen: creates `aster_forge_auth_sessions` and its indexes. A later change is a new entry.

use aster_forge_db_migration::ddl::{binary_key, timestamp};
use aster_forge_db_migration::{CreateForgeTable, ForgeForeignKey, ForgeIndex, ForgeTableName};
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DatabaseBackend;

use super::names;

/// The entry's persistent name, recorded as `com.astercosm.forge.auth.accounts/<NAME>`.
pub(crate) const NAME: &str = "m20261209_000001_sessions";

pub(crate) const ENTRY: CreateForgeTable = CreateForgeTable::new(
    NAME,
    ForgeTableName::new(names::SESSIONS_TABLE),
    create,
    &[
        ForgeIndex::new(
            names::SESSIONS_ACCOUNT_INDEX,
            &[names::SESSION_ACCOUNT_ID, names::SESSION_REVOKED_AT],
        ),
        ForgeIndex::new(
            names::SESSIONS_EXPIRY_INDEX,
            &[names::SESSION_REFRESH_EXPIRES_AT],
        ),
        ForgeIndex::new(
            names::SESSIONS_TOKEN_HASH_INDEX,
            &[names::SESSION_TOKEN_HASH],
        )
        .unique(),
    ],
)
.foreign_keys(&[ACCOUNT_KEY]);

/// A session belongs to an account; an account row is never deleted, so the key never blocks.
const ACCOUNT_KEY: ForgeForeignKey = ForgeForeignKey::new(
    names::SESSIONS_ACCOUNT_KEY,
    names::SESSION_ACCOUNT_ID,
    ForgeTableName::new(crate::ACCOUNTS_TABLE),
    "id",
);

fn create(backend: DatabaseBackend) -> TableCreateStatement {
    Table::create()
        .table(Alias::new(names::SESSIONS_TABLE))
        .if_not_exists()
        // The `sid`: compared byte for byte.
        .col(
            binary_key(backend, names::SESSION_ID, 64)
                .not_null()
                .primary_key(),
        )
        .col(
            ColumnDef::new(Alias::new(names::SESSION_ACCOUNT_ID))
                .big_integer()
                .not_null(),
        )
        .col(
            ColumnDef::new(Alias::new(names::SESSION_VERSION_AT_ISSUE))
                .big_integer()
                .not_null(),
        )
        .col(binary_key(backend, names::SESSION_RESTRICTION, 32).not_null())
        .col(timestamp(backend, names::SESSION_SIGNED_IN_AT).not_null())
        .col(timestamp(backend, names::SESSION_CREATED_AT).not_null())
        .col(timestamp(backend, names::SESSION_REFRESH_EXPIRES_AT).not_null())
        .col(timestamp(backend, names::SESSION_REVOKED_AT).null())
        .col(binary_key(backend, names::SESSION_KIND, 16).not_null())
        // A bearer session's token, hashed; a browser session has none.
        .col(binary_key(backend, names::SESSION_TOKEN_HASH, 64).null())
        // A browser session's current pair (a bearer session has none); the refresh id is the
        // rotation's fence.
        .col(binary_key(backend, names::SESSION_CURRENT_REFRESH_JTI, 128).null())
        .col(timestamp(backend, names::SESSION_CURRENT_ISSUED_AT).null())
        .col(timestamp(backend, names::SESSION_CURRENT_ACCESS_EXPIRES_AT).null())
        .col(binary_key(backend, names::SESSION_PREVIOUS_REFRESH_JTI, 128).null())
        .col(timestamp(backend, names::SESSION_ROTATED_AT).null())
        .to_owned()
}
