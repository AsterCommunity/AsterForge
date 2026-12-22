//! The migration set agrees with the entity: names, identifiers, and the migrated schema on every
//! backend (schema equals entity); the frozen legacy builders render the shipped SQL. These need
//! the crate-private entity, so they live here; the store and the startup contract are tested
//! through the public API in `tests/system_config_table.rs`.

use std::fmt::Write;

use aster_forge_db::schema::{ForgeStore, TableSpec};
use aster_forge_db_migration::testing::{
    EntityTable, assert_forge_identifiers, assert_schema_equals_entities,
};
use aster_forge_db_migration::{ForgeMigrations, MigrationLockOptions, run_product_migrations};
use aster_forge_test::database::TestDatabase;
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DatabaseBackend;

use super::{
    legacy, m20261204_000001_system_config, m20261223_000001_system_config_lock, migrations, names,
};
use crate::system::SystemConfigStore;
use crate::system::store::{dependency_lock, entity};

/// The entity carries its names as literals; the frozen entries use [`names`]. They agree.
/// Every column, in table order.
const COLUMNS: &[&str] = &[
    names::ID,
    names::KEY,
    names::VALUE,
    names::VALUE_TYPE,
    names::REQUIRES_RESTART,
    names::IS_SENSITIVE,
    names::SOURCE,
    names::VISIBILITY,
    names::NAMESPACE,
    names::CATEGORY,
    names::DESCRIPTION,
    names::UPDATED_AT,
    names::UPDATED_BY,
];

#[test]
fn the_entity_uses_the_migration_names() {
    let spec = TableSpec::of::<entity::Entity>();
    assert_eq!(spec.table(), names::TABLE);
    assert_eq!(spec.columns(), COLUMNS, "entity columns, in table order");
    let lock = TableSpec::of::<dependency_lock::Entity>();
    assert_eq!(lock.table(), names::LOCK_TABLE);
    assert_eq!(
        lock.columns(),
        [names::LOCK_ID, names::LOCK_NAME],
        "lock entity columns, in table order"
    );
}

/// The set is the config domain's, declares exactly the store's tables, and its entry names are a
/// persistent contract: changing one breaks every database that recorded it.
#[test]
fn the_set_is_the_config_domain_with_its_entries() {
    let set = migrations();
    assert_eq!(set.domain(), &crate::system::DOMAIN);
    assert_eq!(set.domain().to_string(), "com.astercosm.forge.config");
    assert!(
        set.domain()
            .is_within(&aster_forge_utils::reverse_dns::ReverseDns::new(
                "com.astercosm.forge"
            ))
    );
    assert_eq!(
        <SystemConfigStore as ForgeStore>::DOMAIN,
        crate::system::DOMAIN,
        "the store and the set share one domain constant"
    );
    assert_eq!(
        m20261204_000001_system_config::ENTRY.name(),
        "m20261204_000001_system_config"
    );
    assert_eq!(m20261204_000001_system_config::ENTRY.table(), names::TABLE);
    assert_eq!(
        m20261223_000001_system_config_lock::ENTRY.name(),
        "m20261223_000001_system_config_lock"
    );
    assert_eq!(
        m20261223_000001_system_config_lock::ENTRY.table(),
        names::LOCK_TABLE
    );
}

#[test]
fn every_identifier_fits_the_postgres_limit() {
    assert_forge_identifiers(&m20261204_000001_system_config::ENTRY);
    assert_forge_identifiers(&m20261223_000001_system_config_lock::ENTRY);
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
            legacy::create_system_config_table(DatabaseBackend::Postgres)
                .to_string(PostgresQueryBuilder),
        ),
        (
            "mysql",
            legacy::create_system_config_table(DatabaseBackend::MySql).to_string(MysqlQueryBuilder),
        ),
        (
            "sqlite",
            legacy::create_system_config_table(DatabaseBackend::Sqlite)
                .to_string(SqliteQueryBuilder),
        ),
    ] {
        writeln!(rendered, "-- create_system_config_table {label}\n{sql}")
            .expect("write to a String");
    }
    render_all(
        &mut rendered,
        "drop_system_config_table",
        &legacy::drop_system_config_table(),
    );
    render_all(
        &mut rendered,
        "create_system_config_key_unique_index",
        &legacy::create_system_config_key_unique_index(),
    );
    assert_eq!(rendered, include_str!("legacy_schema.sql"));
    assert_eq!(legacy::SYSTEM_CONFIG_TABLE, "system_config");
    assert_eq!(legacy::import().target(), names::TABLE);
    assert_eq!(legacy::import().source(), legacy::SYSTEM_CONFIG_TABLE);
}

/// The table as the entity describes it, plus the unique key index the entry creates.
fn system_config_table() -> EntityTable {
    EntityTable::of::<entity::Entity>()
        .binary_key(names::KEY)
        .unique_index(names::KEY_UNIQUE_INDEX, &[names::KEY])
}

/// The dependency-lock table as the entity describes it, plus its unique name index.
fn system_config_lock_table() -> EntityTable {
    EntityTable::of::<dependency_lock::Entity>()
        .binary_key(names::LOCK_NAME)
        .unique_index(names::LOCK_NAME_UNIQUE_INDEX, &[names::LOCK_NAME])
}

/// A product without migrations of its own.
struct NoProduct;

impl MigratorTrait for NoProduct {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        Vec::new()
    }
}

/// Migrates `migrated` with the config set only and compares it with the entity built on
/// `expected`.
async fn schema_equals_entity(migrated: TestDatabase, expected: TestDatabase) {
    let (migrated_db, expected_db) = (migrated.connect().await, expected.connect().await);
    run_product_migrations::<NoProduct>(
        &migrated_db,
        ForgeMigrations::new().extend(migrations()),
        &MigrationLockOptions::new("aster-forge-config-schema-test"),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("config migrations");
    assert_schema_equals_entities(
        &migrated_db,
        &expected_db,
        ForgeMigrations::new(),
        [system_config_table(), system_config_lock_table()],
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
        TestDatabase::sqlite("config-schema"),
        TestDatabase::sqlite("config-schema"),
    )
    .await;
}

#[cfg(feature = "database-container-tests")]
mod containers {
    use aster_forge_test::database::TestDatabase;
    use aster_forge_test::suite::TestContainerSuite;

    fn suite() -> TestContainerSuite {
        TestContainerSuite::new("aster-forge-config-schema")
    }

    #[tokio::test]
    async fn postgres_schema_equals_entity() {
        let suite = suite();
        super::schema_equals_entity(
            TestDatabase::postgres(&suite, "config_migrated").await,
            TestDatabase::postgres(&suite, "config_expected").await,
        )
        .await;
    }

    #[tokio::test]
    async fn mysql_schema_equals_entity() {
        let suite = suite();
        super::schema_equals_entity(
            TestDatabase::mysql(&suite, "config_migrated").await,
            TestDatabase::mysql(&suite, "config_expected").await,
        )
        .await;
    }
}
