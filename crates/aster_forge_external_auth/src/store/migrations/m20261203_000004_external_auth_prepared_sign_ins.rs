//! Frozen: creates `aster_forge_external_auth_prepared_sign_ins` and its index (K9, design §2.7).
//! A later change is a new entry.

use aster_forge_db_migration::ddl::binary_key;
use aster_forge_db_migration::{CreateForgeTable, ForgeForeignKey, ForgeIndex, ForgeTableName};
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DatabaseBackend;

use super::names::prepared_sign_ins as names;

/// The entry's persistent name, recorded as `com.astercosm.forge.external_auth/<NAME>`.
pub(super) const NAME: &str = "m20261203_000004_external_auth_prepared_sign_ins";

pub(super) const ENTRY: CreateForgeTable = CreateForgeTable::new(
    NAME,
    ForgeTableName::new(names::TABLE),
    create,
    &[ForgeIndex::new(
        names::EXTERNAL_ID_INDEX,
        &[
            names::ID_KIND,
            names::IDENTITY_NAMESPACE,
            names::EXTERNAL_ID,
        ],
    )
    .unique()],
)
.foreign_keys(&[ACCOUNT_KEY]);

/// The prepared sign-in belongs to an account; an account row is never deleted, so the key
/// never blocks.
const ACCOUNT_KEY: ForgeForeignKey = ForgeForeignKey::new(
    names::ACCOUNT_KEY,
    names::ACCOUNT_ID,
    ForgeTableName::new(aster_forge_auth::ACCOUNTS_TABLE),
    "id",
);

fn create(backend: DatabaseBackend) -> TableCreateStatement {
    Table::create()
        .table(Alias::new(names::TABLE))
        .if_not_exists()
        .col(
            ColumnDef::new(Alias::new(names::ACCOUNT_ID))
                .big_integer()
                .not_null()
                .primary_key(),
        )
        .col(
            ColumnDef::new(Alias::new(names::METHOD))
                .string_len(32)
                .not_null(),
        )
        .col(
            ColumnDef::new(Alias::new(names::PROVIDER_ID))
                .big_integer()
                .null(),
        )
        // A small integer: the unique key's other columns take (512 + 255) × 4 bytes of
        // `MySQL`'s 3072-byte index limit.
        .col(
            ColumnDef::new(Alias::new(names::ID_KIND))
                .small_integer()
                .null(),
        )
        // Byte for byte, as the identity key: the issuer for both methods.
        .col(binary_key(backend, names::IDENTITY_NAMESPACE, 512).not_null())
        .col(binary_key(backend, names::EXTERNAL_ID, 255).null())
        .to_owned()
}
