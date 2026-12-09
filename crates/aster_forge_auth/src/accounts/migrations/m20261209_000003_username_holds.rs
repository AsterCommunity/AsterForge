//! Frozen once released: creates `aster_forge_auth_username_holds` (one row per username a
//! registration claimed) and its index. A later change is a new entry.

use aster_forge_db_migration::ddl::{binary_key, timestamp};
use aster_forge_db_migration::{CreateForgeTable, ForgeIndex, ForgeTableName};
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DatabaseBackend;

use super::names;

/// The entry's persistent name, recorded as `com.astercosm.forge.auth.accounts/<NAME>`.
pub(crate) const NAME: &str = "m20261209_000003_username_holds";

pub(crate) const ENTRY: CreateForgeTable = CreateForgeTable::new(
    NAME,
    ForgeTableName::new(names::HOLD_TABLE),
    create,
    &[ForgeIndex::new(
        names::HELD_UNTIL_INDEX,
        &[names::HELD_UNTIL],
    )],
);

fn create(backend: DatabaseBackend) -> TableCreateStatement {
    Table::create()
        .table(Alias::new(names::HOLD_TABLE))
        .if_not_exists()
        // Compared byte for byte, as the account table's username: `MySQL`'s default collation
        // would fold case and pad trailing spaces.
        .col(
            binary_key(backend, names::HOLD_USERNAME, 64)
                .not_null()
                .primary_key(),
        )
        .col(timestamp(backend, names::HELD_UNTIL).not_null())
        .to_owned()
}
