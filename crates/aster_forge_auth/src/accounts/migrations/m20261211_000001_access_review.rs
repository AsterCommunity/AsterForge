//! Frozen once released: adds `access_review_due` to `aster_forge_auth_accounts`. A later change is
//! a new entry.

use aster_forge_db_migration::{AddForgeColumns, AddedColumn, ForgeTableName};
use sea_orm_migration::prelude::ColumnType;
use sea_orm_migration::sea_orm::DatabaseBackend;

use super::names;

/// The entry's persistent name, recorded as `com.astercosm.forge.auth.accounts/<NAME>`.
pub(crate) const NAME: &str = "m20261211_000001_access_review";

pub(crate) const ENTRY: AddForgeColumns =
    AddForgeColumns::new(NAME, ForgeTableName::new(names::TABLE), columns, &[]);

/// `NOT NULL` with the default `false`: existing accounts and an old writer's inserts have no
/// review due.
fn columns(_backend: DatabaseBackend) -> Vec<AddedColumn> {
    vec![AddedColumn::with_default(
        names::ACCESS_REVIEW_DUE,
        ColumnType::Boolean,
        false,
    )]
}
