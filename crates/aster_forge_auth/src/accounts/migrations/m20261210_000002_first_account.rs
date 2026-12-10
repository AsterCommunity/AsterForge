//! Frozen once released: creates `aster_forge_auth_first_account`, the one row that says an
//! account was created or imported here once, and writes that row on a database that already has
//! account rows. A later change is a new entry.

use aster_forge_db::ExecuteSql as _;
use aster_forge_db_migration::ddl::timestamp;
use aster_forge_db_migration::{CreateForgeTable, ForgeTableName};
use sea_orm_migration::async_trait::async_trait;
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DatabaseBackend;

use super::names;

/// The entry's persistent name, recorded as `com.astercosm.forge.auth.accounts/<NAME>`.
pub(crate) const NAME: &str = "m20261210_000002_first_account";

/// The table, as [`ENTRY`] creates it. Never added to a set on its own: [`ENTRY`] runs it, then the
/// backfill.
pub(crate) const TABLE: CreateForgeTable = CreateForgeTable::new(
    NAME,
    ForgeTableName::new(names::FIRST_ACCOUNT_TABLE),
    create,
    &[],
);

/// The entry: [`TABLE`], then the row, written from the account rows already there (any row,
/// deleted accounts included) when there are any.
pub(crate) const ENTRY: FirstAccountEntry = FirstAccountEntry;

/// The entry type: a [`CreateForgeTable`] followed by its backfill.
#[derive(Clone, Copy)]
pub(crate) struct FirstAccountEntry;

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

/// Writes the row from the earliest account when the account table has rows and the row is not
/// there yet: a database whose accounts were created or imported before this entry. Idempotent,
/// so a rerun after an interrupted first run completes it. The aggregate is read from a derived
/// table, so no backend needs `HAVING` without `GROUP BY` (`SQLite` has it from 3.39 only).
fn backfill() -> String {
    format!(
        "INSERT INTO {first} ({id}, {created_at}) \
         SELECT 1, earliest.first_at FROM \
         (SELECT MIN({account_created_at}) AS first_at FROM {accounts}) AS earliest \
         WHERE earliest.first_at IS NOT NULL AND NOT EXISTS (SELECT 1 FROM {first})",
        first = names::FIRST_ACCOUNT_TABLE,
        id = names::FIRST_ACCOUNT_ID,
        created_at = names::FIRST_ACCOUNT_CREATED_AT,
        accounts = names::TABLE,
        account_created_at = names::CREATED_AT,
    )
}

impl MigrationName for FirstAccountEntry {
    fn name(&self) -> &str {
        NAME
    }
}

#[async_trait]
impl MigrationTrait for FirstAccountEntry {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        TABLE.up(manager).await?;
        let written = manager
            .get_connection()
            .execute_sql(&backfill())
            .await?
            .rows_affected();
        aster_forge_logging::debug!(
            table = names::FIRST_ACCOUNT_TABLE,
            written,
            "the first account's row backfilled from the account table"
        );
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        TABLE.down(manager).await
    }
}
