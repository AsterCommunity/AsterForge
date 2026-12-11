//! The migration set agrees with the entity: names, identifiers, and the migrated schema on every
//! backend (schema equals entity); the frozen legacy builders render the shipped SQL. These need
//! the crate-private entity, so they live here; the store and the startup contract are tested
//! through the public API in `tests/runtime_lease_table.rs`.

use std::fmt::Write;

use aster_forge_db::schema::{ForgeStore, TableSpec};
use aster_forge_db_migration::testing::{
    EntityTable, assert_forge_identifiers, assert_schema_equals_entities,
};
use aster_forge_db_migration::{ForgeMigrations, MigrationLockOptions, run_product_migrations};
use aster_forge_test::database::TestDatabase;
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DatabaseBackend;

use super::{legacy, m20261204_000001_runtime_leases, migrations, names};
use crate::RuntimeLeaseDbStore;
use crate::lease::store::entity;

/// Every column, in table order.
const COLUMNS: &[&str] = &[
    names::ID,
    names::OWNER_ID,
    names::EXPIRES_AT,
    names::LAST_RENEWED_AT,
    names::CREATED_AT,
    names::UPDATED_AT,
    names::GENERATION,
];

/// The entity carries its names as literals; the frozen entries use [`names`]. They agree.
#[test]
fn the_entity_uses_the_migration_names() {
    let spec = TableSpec::of::<entity::Entity>();
    assert_eq!(spec.table(), names::TABLE);
    assert_eq!(spec.columns(), COLUMNS, "entity columns, in table order");
}

/// The set is the runtime domain's, declares exactly the store's tables, and its entry names are a
/// persistent contract: changing one breaks every database that recorded it.
#[test]
fn the_set_is_the_runtime_domain_with_its_entries() {
    let set = migrations();
    assert_eq!(set.domain(), &crate::DOMAIN);
    assert_eq!(set.domain().to_string(), "com.astercosm.forge.runtime");
    assert!(
        set.domain()
            .is_within(&aster_forge_utils::reverse_dns::ReverseDns::new(
                "com.astercosm.forge"
            ))
    );
    assert_eq!(
        <RuntimeLeaseDbStore as ForgeStore>::DOMAIN,
        crate::DOMAIN,
        "the store and the set share one domain constant"
    );
    assert_eq!(
        m20261204_000001_runtime_leases::ENTRY.name(),
        "m20261204_000001_runtime_leases"
    );
    assert_eq!(m20261204_000001_runtime_leases::ENTRY.table(), names::TABLE);
}

#[test]
fn every_identifier_fits_the_postgres_limit() {
    assert_forge_identifiers(&m20261204_000001_runtime_leases::ENTRY);
}

/// One statement on every backend, as the golden file lists it.
fn render_all<S: SchemaStatementBuilder>(out: &mut String, name: &str, statement: &S) {
    use sea_orm_migration::sea_orm::sea_query::{
        MysqlQueryBuilder, PostgresQueryBuilder, SqliteQueryBuilder,
    };
    for (label, sql) in [
        ("postgres", statement.to_string(PostgresQueryBuilder)),
        ("mysql", statement.to_string(MysqlQueryBuilder)),
        ("sqlite", statement.to_string(SqliteQueryBuilder)),
    ] {
        writeln!(out, "-- {name} {label}\n{sql}").expect("write to a String");
    }
}

/// The frozen legacy builders render, byte for byte, the SQL products shipped migrations with.
#[test]
fn legacy_builders_render_exactly_the_shipped_sql() {
    use sea_orm_migration::sea_orm::sea_query::{
        MysqlQueryBuilder, PostgresQueryBuilder, SqliteQueryBuilder,
    };

    let mut rendered = String::new();
    for (label, sql) in [
        (
            "postgres",
            legacy::create_runtime_leases_table(DatabaseBackend::Postgres)
                .to_string(PostgresQueryBuilder),
        ),
        (
            "mysql",
            legacy::create_runtime_leases_table(DatabaseBackend::MySql)
                .to_string(MysqlQueryBuilder),
        ),
        (
            "sqlite",
            legacy::create_runtime_leases_table(DatabaseBackend::Sqlite)
                .to_string(SqliteQueryBuilder),
        ),
    ] {
        writeln!(rendered, "-- create_runtime_leases_table {label}\n{sql}")
            .expect("write to a String");
    }
    render_all(
        &mut rendered,
        "drop_runtime_leases_table",
        &legacy::drop_runtime_leases_table(),
    );
    assert_eq!(rendered, include_str!("legacy_schema.sql"));
    assert_eq!(legacy::RUNTIME_LEASES_TABLE, "runtime_leases");
    assert_eq!(legacy::import().target(), names::TABLE);
    assert_eq!(legacy::import().source(), legacy::RUNTIME_LEASES_TABLE);
}

/// The table as the entity describes it, plus the binary keys the entry creates.
fn runtime_leases_table() -> EntityTable {
    EntityTable::of::<entity::Entity>()
        .binary_key(names::ID)
        .binary_key(names::OWNER_ID)
}

/// A product without migrations of its own.
struct NoProduct;

impl MigratorTrait for NoProduct {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        Vec::new()
    }
}

/// Migrates `migrated` with the runtime set only and compares it with the entity built on
/// `expected`.
async fn schema_equals_entity(migrated: TestDatabase, expected: TestDatabase) {
    let (migrated_db, expected_db) = (migrated.connect().await, expected.connect().await);
    run_product_migrations::<NoProduct>(
        &migrated_db,
        ForgeMigrations::new().extend(migrations()),
        &MigrationLockOptions::new("aster-forge-runtime-schema-test"),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("runtime migrations");
    assert_schema_equals_entities(
        &migrated_db,
        &expected_db,
        ForgeMigrations::new(),
        [runtime_leases_table()],
    )
    .await;
    migrated_db.close().await.expect("close");
    expected_db.close().await.expect("close");
    migrated.cleanup().await;
    expected.cleanup().await;
}

#[tokio::test]
async fn sqlite_schema_equals_entity() {
    schema_equals_entity(
        TestDatabase::sqlite("runtime-schema"),
        TestDatabase::sqlite("runtime-schema"),
    )
    .await;
}

#[cfg(feature = "database-container-tests")]
mod containers {
    use aster_forge_test::database::TestDatabase;
    use aster_forge_test::suite::TestContainerSuite;

    fn suite() -> TestContainerSuite {
        TestContainerSuite::new("aster-forge-runtime-schema")
    }

    #[tokio::test]
    async fn postgres_schema_equals_entity() {
        let suite = suite();
        super::schema_equals_entity(
            TestDatabase::postgres(&suite, "runtime_migrated").await,
            TestDatabase::postgres(&suite, "runtime_expected").await,
        )
        .await;
    }

    #[tokio::test]
    async fn mysql_schema_equals_entity() {
        let suite = suite();
        super::schema_equals_entity(
            TestDatabase::mysql(&suite, "runtime_migrated").await,
            TestDatabase::mysql(&suite, "runtime_expected").await,
        )
        .await;
    }
}
