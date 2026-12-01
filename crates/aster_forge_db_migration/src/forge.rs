//! Forge-owned migrations for Forge's own infrastructure tables.
//!
//! Products append [`forge_migrations`] once to their `MigratorTrait` list.
//! Every later Forge schema change ships as a new entry in that list, so
//! upgrading Forge brings its migrations along and products never hand-write
//! a migration for a Forge-owned table again.
//!
//! Contract:
//!
//! - Names are `forge_m<date>_<seq>_<what>` and are persistent: they are
//!   recorded in every product's migration history, so an entry is never
//!   renamed, removed or reordered. New entries are only appended.
//! - Every `up` is idempotent and inspects the catalog first. It is safe on a
//!   fresh database, on one whose tables were created by the product's own
//!   earlier migrations (under product migration names), and when run twice.
//! - Every entry works on `SQLite`, `PostgreSQL` and `MySQL`.

use aster_forge_db::runtime_lease::{
    FORGE_RUNTIME_LEASE_GENERATION_MIGRATION, FORGE_RUNTIME_LEASES_MIGRATION,
    RUNTIME_LEASE_GENERATION_COLUMN, RUNTIME_LEASES_TABLE, create_runtime_leases_table,
};
use sea_orm_migration::async_trait::async_trait;
use sea_orm_migration::prelude::*;

/// Forge's infrastructure-table migrations, in their fixed order.
///
/// Append the result once to the product's migration list, typically at the
/// end:
///
/// ```ignore
/// fn migrations() -> Vec<Box<dyn MigrationTrait>> {
///     let mut migrations: Vec<Box<dyn MigrationTrait>> = vec![
///         Box::new(m20260606_000001_foundation_schema::Migration),
///         // ... product migrations ...
///     ];
///     migrations.extend(aster_forge_db_migration::forge_migrations());
///     migrations
/// }
/// ```
///
/// Products that created a Forge table under their own migration name keep
/// that migration; the Forge entry then finds the table and only applies what
/// is missing.
#[must_use]
pub fn forge_migrations() -> Vec<Box<dyn MigrationTrait>> {
    vec![
        Box::new(RuntimeLeasesTable),
        Box::new(RuntimeLeaseGeneration),
    ]
}

/// Creates `runtime_leases` (original shape) when it does not exist yet.
///
/// `down` is a no-op: the table may have been created by a product migration
/// that still owns dropping it, and an empty lease table left behind after a
/// rollback is harmless; `up` finds it again.
struct RuntimeLeasesTable;

impl MigrationName for RuntimeLeasesTable {
    fn name(&self) -> &str {
        FORGE_RUNTIME_LEASES_MIGRATION
    }
}

#[async_trait]
impl MigrationTrait for RuntimeLeasesTable {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        ensure_runtime_leases_table(manager).await
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        Ok(())
    }
}

/// Adds the `generation` fencing column when it is missing.
///
/// Existing rows get generation 0; the first acquisition after the upgrade
/// moves them to 1. A missing table is created first rather than skipped, so
/// the lease store never meets a half-migrated schema. `down` drops the column
/// again when present; generations restart from 0 if it is re-added, so roll
/// it back only together with the binaries that use it.
struct RuntimeLeaseGeneration;

impl MigrationName for RuntimeLeaseGeneration {
    fn name(&self) -> &str {
        FORGE_RUNTIME_LEASE_GENERATION_MIGRATION
    }
}

#[async_trait]
impl MigrationTrait for RuntimeLeaseGeneration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        ensure_runtime_leases_table(manager).await?;
        if manager
            .has_column(RUNTIME_LEASES_TABLE, RUNTIME_LEASE_GENERATION_COLUMN)
            .await?
        {
            return Ok(());
        }
        manager
            .alter_table(add_runtime_lease_generation_column())
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        if !manager.has_table(RUNTIME_LEASES_TABLE).await?
            || !manager
                .has_column(RUNTIME_LEASES_TABLE, RUNTIME_LEASE_GENERATION_COLUMN)
                .await?
        {
            return Ok(());
        }
        manager
            .alter_table(drop_runtime_lease_generation_column())
            .await
    }
}

async fn ensure_runtime_leases_table(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    if manager.has_table(RUNTIME_LEASES_TABLE).await? {
        return Ok(());
    }
    manager
        .create_table(create_runtime_leases_table(manager.get_database_backend()))
        .await
}

/// 64-bit `NOT NULL DEFAULT 0` (`bigint` on `PostgreSQL`/`MySQL`, `integer`
/// on `SQLite`).
fn add_runtime_lease_generation_column() -> TableAlterStatement {
    Table::alter()
        .table(Alias::new(RUNTIME_LEASES_TABLE))
        .add_column(
            ColumnDef::new(Alias::new(RUNTIME_LEASE_GENERATION_COLUMN))
                .big_integer()
                .not_null()
                .default(0),
        )
        .to_owned()
}

fn drop_runtime_lease_generation_column() -> TableAlterStatement {
    Table::alter()
        .table(Alias::new(RUNTIME_LEASES_TABLE))
        .drop_column(Alias::new(RUNTIME_LEASE_GENERATION_COLUMN))
        .to_owned()
}

#[cfg(test)]
mod tests {
    use sea_orm_migration::sea_orm::sea_query::{
        MysqlQueryBuilder, PostgresQueryBuilder, SqliteQueryBuilder,
    };

    use super::*;

    /// The names are recorded in product migration histories: changing,
    /// removing or reordering one breaks every deployed product.
    #[test]
    fn forge_migration_names_and_order_are_a_stable_contract() {
        let names: Vec<String> = forge_migrations()
            .iter()
            .map(|migration| migration.name().to_string())
            .collect();
        assert_eq!(
            names,
            [
                "forge_m20261201_000001_runtime_leases",
                "forge_m20261201_000002_runtime_lease_generation",
            ]
        );
    }

    #[test]
    fn generation_column_statements_are_portable() {
        let add = add_runtime_lease_generation_column();
        assert_eq!(
            add.to_string(SqliteQueryBuilder),
            "ALTER TABLE \"runtime_leases\" ADD COLUMN \"generation\" integer NOT NULL DEFAULT 0"
        );
        assert_eq!(
            add.to_string(PostgresQueryBuilder),
            "ALTER TABLE \"runtime_leases\" ADD COLUMN \"generation\" bigint NOT NULL DEFAULT 0"
        );
        assert_eq!(
            add.to_string(MysqlQueryBuilder),
            "ALTER TABLE `runtime_leases` ADD COLUMN `generation` bigint NOT NULL DEFAULT 0"
        );
        assert_eq!(
            drop_runtime_lease_generation_column().to_string(MysqlQueryBuilder),
            "ALTER TABLE `runtime_leases` DROP COLUMN `generation`"
        );
    }
}
