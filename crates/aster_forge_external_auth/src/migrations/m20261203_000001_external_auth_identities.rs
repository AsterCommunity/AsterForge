//! Frozen: creates `aster_forge_external_auth_identities` and its indexes. A later change is a
//! new entry.

use aster_forge_db_migration::ddl::{binary_key, timestamp};
use aster_forge_db_migration::{CreateForgeTable, ForgeForeignKey, ForgeIndex, ForgeTableName};
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DatabaseBackend;

use super::names::identities as names;

/// The entry's persistent name, recorded as `com.astercosm.forge.external_auth/<NAME>`.
pub(super) const NAME: &str = "m20261203_000001_external_auth_identities";

pub(super) const ENTRY: CreateForgeTable = CreateForgeTable::new(
    NAME,
    ForgeTableName::new(names::TABLE),
    create,
    &[
        ForgeIndex::new(
            names::NAMESPACE_SUBJECT_INDEX,
            &[names::IDENTITY_NAMESPACE, names::SUBJECT],
        )
        .unique(),
        ForgeIndex::new(
            names::PROVIDER_SUBJECT_INDEX,
            &[names::PROVIDER_ID, names::SUBJECT],
        )
        .unique(),
        ForgeIndex::new(
            names::ACCOUNT_PROVIDER_INDEX,
            &[names::ACCOUNT_ID, names::PROVIDER_ID],
        )
        .unique(),
        ForgeIndex::new(
            names::ACCOUNT_CREATED_ID_INDEX,
            &[names::ACCOUNT_ID, names::CREATED_AT, names::ID],
        ),
    ],
)
.foreign_keys(&[ACCOUNT_KEY]);

/// The identity belongs to an account (the account indexes above lead with the column); an
/// account row is never deleted, so the key never blocks.
const ACCOUNT_KEY: ForgeForeignKey = ForgeForeignKey::new(
    names::ACCOUNT_KEY,
    names::ACCOUNT_ID,
    ForgeTableName::new(aster_forge_auth::shared::ACCOUNTS_TABLE),
    "id",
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
        .col(
            ColumnDef::new(Alias::new(names::ACCOUNT_ID))
                .big_integer()
                .not_null(),
        )
        .col(
            ColumnDef::new(Alias::new(names::PROVIDER_ID))
                .big_integer()
                .not_null(),
        )
        // The identity key compares byte for byte: `MySQL`'s default collation would fold case
        // and merge distinct subjects. Never widen either column: (512 + 255) × 4 bytes is just
        // within `MySQL`'s 3072-byte index limit.
        .col(binary_key(backend, names::IDENTITY_NAMESPACE, 512).not_null())
        .col(binary_key(backend, names::SUBJECT, 255).not_null())
        .col(
            ColumnDef::new(Alias::new(names::EMAIL_SNAPSHOT))
                .string_len(255)
                .null(),
        )
        .col(
            ColumnDef::new(Alias::new(names::DISPLAY_NAME_SNAPSHOT))
                .string_len(255)
                .null(),
        )
        .col(timestamp(backend, names::CREATED_AT).not_null())
        .col(timestamp(backend, names::UPDATED_AT).not_null())
        .col(timestamp(backend, names::LAST_LOGIN_AT).null())
        .to_owned()
}
