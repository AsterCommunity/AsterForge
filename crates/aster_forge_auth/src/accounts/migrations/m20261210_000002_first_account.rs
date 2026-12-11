//! Frozen once released: creates `aster_forge_auth_first_account`, the one row that says an
//! account was created or imported here once. A later change is a new entry.

use aster_forge_db_migration::ddl::timestamp;
use aster_forge_db_migration::{CreateForgeTable, ForgeTableName};
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DatabaseBackend;

use super::names;

/// The entry's persistent name, recorded as `com.astercosm.forge.auth.accounts/<NAME>`.
pub(crate) const NAME: &str = "m20261210_000002_first_account";

/// The entry: the table, empty. The first account's creation (`AccountStore::create_row`) or
/// import writes its row.
pub(crate) const ENTRY: CreateForgeTable = CreateForgeTable::new(
    NAME,
    ForgeTableName::new(names::FIRST_ACCOUNT_TABLE),
    create,
    &[],
);

fn create(backend: DatabaseBackend) -> TableCreateStatement {
    Table::create()
        .table(Alias::new(names::FIRST_ACCOUNT_TABLE))
        .if_not_exists()
        .col(
            ColumnDef::new(Alias::new(names::FIRST_ACCOUNT_ID))
                .integer()
                .not_null()
                .primary_key(),
        )
        .col(timestamp(backend, names::FIRST_ACCOUNT_CREATED_AT).not_null())
        .to_owned()
}
