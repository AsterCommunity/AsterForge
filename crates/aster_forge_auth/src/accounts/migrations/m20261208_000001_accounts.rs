//! Frozen: creates `aster_forge_auth_accounts` and its indexes. A later change is a new entry.

use aster_forge_db_migration::ddl::{binary_key, timestamp};
use aster_forge_db_migration::{CreateForgeTable, ForgeIndex, ForgeTableName};
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DatabaseBackend;

use super::names;

/// The entry's persistent name, recorded as `com.astercosm.forge.auth.accounts/<NAME>`.
pub(crate) const NAME: &str = "m20261208_000001_accounts";

pub(crate) const ENTRY: CreateForgeTable = CreateForgeTable::new(
    NAME,
    ForgeTableName::new(names::TABLE),
    create,
    &[
        ForgeIndex::new(names::PUBLIC_ID_INDEX, &[names::PUBLIC_ID]).unique(),
        ForgeIndex::new(names::USERNAME_INDEX, &[names::USERNAME]).unique(),
        ForgeIndex::new(names::EMAIL_INDEX, &[names::EMAIL]).unique(),
        ForgeIndex::new(
            names::CREATED_INDEX,
            &[names::DELETED_AT, names::CREATED_AT, names::ID],
        ),
        ForgeIndex::new(
            names::STATUS_INDEX,
            &[
                names::DELETED_AT,
                names::STATUS,
                names::CREATED_AT,
                names::ID,
            ],
        ),
    ],
);

fn create(backend: DatabaseBackend) -> TableCreateStatement {
    Table::create()
        .table(Alias::new(names::TABLE))
        .if_not_exists()
        .col(
            ColumnDef::new(Alias::new(names::ID))
                .big_integer()
                .not_null()
                .auto_increment()
                .primary_key(),
        )
        // Every compared column compares byte for byte: `MySQL`'s default collation would fold
        // case and pad trailing spaces, merging distinct accounts.
        .col(binary_key(backend, names::PUBLIC_ID, 36).not_null())
        .col(binary_key(backend, names::USERNAME, 64).not_null())
        .col(binary_key(backend, names::EMAIL, 254).null())
        .col(binary_key(backend, names::EMAIL_STANDING, 32).null())
        .col(timestamp(backend, names::EMAIL_PROVEN_AT).null())
        .col(binary_key(backend, names::PENDING_EMAIL, 254).null())
        // The rehash's fence (`WHERE password_hash = ?`).
        .col(binary_key(backend, names::PASSWORD_HASH, 255).null())
        .col(binary_key(backend, names::STATUS, 16).not_null())
        .col(
            ColumnDef::new(Alias::new(names::MUST_CHANGE_PASSWORD))
                .boolean()
                .not_null(),
        )
        // An access review is due after a password reset, until the account confirms its ways
        // in (`AccountFlows::finish_access_review`).
        .col(
            ColumnDef::new(Alias::new(names::ACCESS_REVIEW_DUE))
                .boolean()
                .not_null()
                .default(false),
        )
        .col(
            ColumnDef::new(Alias::new(names::SESSION_VERSION))
                .big_integer()
                .not_null(),
        )
        // The end of an account's registration window while it awaits activation; `NULL` for
        // every other account (imports included).
        .col(timestamp(backend, names::REGISTRATION_EXPIRES_AT).null())
        .col(timestamp(backend, names::DELETED_AT).null())
        // When the account purge finished; the reconcile queues it again until it does.
        .col(timestamp(backend, names::PURGED_AT).null())
        .col(timestamp(backend, names::CREATED_AT).not_null())
        .col(timestamp(backend, names::UPDATED_AT).not_null())
        .to_owned()
}
