//! Frozen once released: adds `registration_expires_at` to `aster_forge_auth_accounts`, with its
//! index. A later change is a new entry.

use aster_forge_db_migration::ddl::timestamp_type;
use aster_forge_db_migration::{AddForgeColumns, AddedColumn, ForgeIndex, ForgeTableName};
use sea_orm_migration::sea_orm::DatabaseBackend;

use super::names;

/// The entry's persistent name, recorded as `com.astercosm.forge.auth.accounts/<NAME>`.
pub(crate) const NAME: &str = "m20261210_000001_registration_expiry";

pub(crate) const ENTRY: AddForgeColumns = AddForgeColumns::new(
    NAME,
    ForgeTableName::new(names::TABLE),
    columns,
    &[ForgeIndex::new(
        names::REGISTRATION_EXPIRY_INDEX,
        &[names::REGISTRATION_EXPIRES_AT],
    )],
);

fn columns(backend: DatabaseBackend) -> Vec<AddedColumn> {
    vec![AddedColumn::nullable(
        names::REGISTRATION_EXPIRES_AT,
        timestamp_type(backend),
    )]
}
