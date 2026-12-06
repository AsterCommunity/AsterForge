//! The migration set agrees with the entity: names, identifiers, and the migrated schema on every
//! backend (schema equals entity); the frozen legacy builders render the shipped SQL. These need
//! the crate-private entity, so they live here; the store and the startup contract are tested
//! through the public API in `tests/scheduled_task_table.rs`.

use std::fmt::Write;

use aster_forge_db::schema::{ForgeStore, TableSpec};
use aster_forge_db_migration::test_support::{
    EntityTable, assert_forge_identifiers, assert_schema_equals_entities,
};
use aster_forge_db_migration::{ForgeMigrations, MigrationLockOptions, run_product_migrations};
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{Database, DatabaseBackend, DatabaseConnection};

use super::{legacy, m20261204_000001_scheduled_tasks, migrations, names};
use crate::ScheduledTaskDbStore;
use crate::store::entity;

/// The entity carries its names as literals; the frozen entries use [`names`]. They agree.
#[test]
fn the_entity_uses_the_migration_names() {
    let spec = TableSpec::of::<entity::Entity>();
    assert_eq!(spec.table(), names::TABLE);
    assert_eq!(
        spec.columns(),
        names::COLUMNS,
        "entity columns, in table order"
    );
}

/// The key columns are exactly as wide as the key's limits, so every valid key fits and the
/// schema-equals-entity tests tie the entry's widths to the same numbers.
/// A legacy import's database failure prints no driver text: not in `Display`, `Debug` or any
/// source (#261).
#[test]
fn import_database_errors_print_no_driver_text() {
    let error = legacy::ScheduledTaskImportError::from(sea_orm::DbErr::Custom(
        "driver says task secret-task-id".to_owned(),
    ));
    let mut shown = format!("{error:?}");
    let mut next: Option<&(dyn std::error::Error + 'static)> = Some(&error);
    while let Some(error) = next {
        shown.push_str(&error.to_string());
        next = error.source();
    }
    assert!(!shown.contains("secret-task-id"), "{shown}");
}

#[test]
fn the_key_columns_are_the_key_limits() {
    use sea_orm::{ColumnTrait, ColumnType, sea_query::StringLen};

    let width = |column: entity::Column| match column.def().get_column_type() {
        ColumnType::String(StringLen::N(width)) => usize::try_from(*width).expect("width"),
        other => panic!("{column:?} is {other:?}"),
    };
    assert_eq!(
        width(entity::Column::TaskId),
        crate::SCHEDULED_TASK_ID_MAX_LEN
    );
    assert_eq!(
        width(entity::Column::Namespace),
        aster_forge_utils::reverse_dns::REVERSE_DNS_MAX_LEN
    );
    assert_eq!(
        width(entity::Column::TaskName),
        crate::SCHEDULED_TASK_NAME_MAX_LEN
    );
}

/// The set is the tasks domain's, declares exactly the store's tables, and its entry names are a
/// persistent contract: changing one breaks every database that recorded it.
#[test]
fn the_set_is_the_tasks_domain_with_its_entries() {
    let set = migrations();
    assert_eq!(set.domain(), &crate::DOMAIN);
    assert_eq!(set.domain().to_string(), "com.astercosm.forge.tasks");
    assert!(
        set.domain()
            .is_within(&aster_forge_db::schema::ReverseDns::new(
                "com.astercosm.forge"
            ))
    );
    assert_eq!(
        <ScheduledTaskDbStore as ForgeStore>::DOMAIN,
        crate::DOMAIN,
        "the store and the set share one domain constant"
    );
    assert_eq!(
        m20261204_000001_scheduled_tasks::ENTRY.name(),
        "m20261204_000001_scheduled_tasks"
    );
    assert_eq!(
        m20261204_000001_scheduled_tasks::ENTRY.table(),
        names::TABLE
    );
}

#[test]
fn every_identifier_fits_the_postgres_limit() {
    assert_forge_identifiers(&m20261204_000001_scheduled_tasks::ENTRY);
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
            legacy::create_scheduled_tasks_table(DatabaseBackend::Postgres)
                .to_string(PostgresQueryBuilder),
        ),
        (
            "mysql",
            legacy::create_scheduled_tasks_table(DatabaseBackend::MySql)
                .to_string(MysqlQueryBuilder),
        ),
        (
            "sqlite",
            legacy::create_scheduled_tasks_table(DatabaseBackend::Sqlite)
                .to_string(SqliteQueryBuilder),
        ),
    ] {
        writeln!(rendered, "-- create_scheduled_tasks_table {label}\n{sql}")
            .expect("write to a String");
    }
    render_all(
        &mut rendered,
        "drop_scheduled_tasks_table",
        &legacy::drop_scheduled_tasks_table(),
    );
    render_all(
        &mut rendered,
        "create_scheduled_tasks_namespace_name_unique_index",
        &legacy::create_scheduled_tasks_namespace_name_unique_index(),
    );
    render_all(
        &mut rendered,
        "create_scheduled_tasks_next_run_index",
        &legacy::create_scheduled_tasks_next_run_index(),
    );
    assert_eq!(rendered, include_str!("legacy_schema.sql"));
    assert_eq!(legacy::SCHEDULED_TASKS_TABLE, "scheduled_tasks");
    assert_eq!(
        legacy::SCHEDULED_TASK_NEXT_RUN_INDEX,
        "idx_scheduled_tasks_next_run"
    );
    assert_eq!(
        legacy::SCHEDULED_TASK_NAMESPACE_NAME_UNIQUE_INDEX,
        "idx_scheduled_tasks_namespace_name_unique"
    );
    assert_eq!(legacy::import(&[]).target(), names::TABLE);
    assert_eq!(legacy::import(&[]).source(), legacy::SCHEDULED_TASKS_TABLE);
}

/// The table as the entity describes it, plus the indexes the entry creates.
fn scheduled_tasks_table() -> EntityTable {
    use names::{ID, NAME, NAMESPACE, NAMESPACE_NAME_UNIQUE_INDEX, NEXT_RUN_AT, NEXT_RUN_INDEX};
    EntityTable::of::<entity::Entity>()
        .unique_index(NAMESPACE_NAME_UNIQUE_INDEX, &[NAMESPACE, NAME])
        .index(NEXT_RUN_INDEX, &[NEXT_RUN_AT])
        .binary_key(ID)
        .binary_key(NAMESPACE)
        .binary_key(NAME)
}

/// A product without migrations of its own.
struct NoProduct;

impl MigratorTrait for NoProduct {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        Vec::new()
    }
}

/// Migrates `migrated` with the tasks set only and compares it with the entity built on
/// `expected`.
async fn schema_equals_entity(migrated: &DatabaseConnection, expected: &DatabaseConnection) {
    run_product_migrations::<NoProduct>(
        migrated,
        ForgeMigrations::new().extend(migrations()),
        &MigrationLockOptions::new("aster-forge-tasks-schema-test"),
    )
    .await
    .expect("tasks migrations");
    assert_schema_equals_entities(migrated, expected, [scheduled_tasks_table()]).await;
}

#[tokio::test]
async fn sqlite_schema_equals_entity() {
    let directory = aster_forge_test::temp::TestTempDir::new("tasks-schema");
    let connect = |file: &str| {
        let mut options = sea_orm_migration::sea_orm::ConnectOptions::new(
            aster_forge_test::temp::sqlite_database_url(directory.join(file)),
        );
        options.max_connections(1);
        options
    };
    let migrated = Database::connect(connect("migrated.db"))
        .await
        .expect("sqlite");
    let expected = Database::connect(connect("expected.db"))
        .await
        .expect("sqlite");
    schema_equals_entity(&migrated, &expected).await;
    migrated.close().await.expect("close");
    expected.close().await.expect("close");
}

#[cfg(feature = "database-container-tests")]
mod containers {
    use aster_forge_db::ExecuteSql as _;
    use aster_forge_test::mysql::MysqlTestContainer;
    use aster_forge_test::postgres::PostgresTestContainer;
    use aster_forge_test::suite::TestContainerSuite;
    use sea_orm_migration::sea_orm::Database;

    fn suite() -> TestContainerSuite {
        TestContainerSuite::new("aster-forge-tasks-schema")
    }

    fn unique(prefix: &str) -> String {
        format!("{prefix}_{}", uuid::Uuid::new_v4().simple())
    }

    #[tokio::test]
    async fn postgres_schema_equals_entity() {
        let container = PostgresTestContainer::start(&suite()).await;
        let migrated_database = container.create_database(&unique("tasks_migrated")).await;
        let expected_database = container.create_database(&unique("tasks_expected")).await;
        let migrated = migrated_database.connect().await;
        let expected = expected_database.connect().await;
        super::schema_equals_entity(&migrated, &expected).await;
        migrated.close().await.expect("close");
        expected.close().await.expect("close");
        migrated_database.cleanup().await;
        expected_database.cleanup().await;
    }

    #[tokio::test]
    async fn mysql_schema_equals_entity() {
        let container = MysqlTestContainer::start(&suite()).await;
        let names = [unique("tasks_migrated"), unique("tasks_expected")];
        let root = Database::connect(container.root_url())
            .await
            .expect("mysql root");
        for name in &names {
            container.remember_resource(name);
            root.execute_sql(&format!("CREATE DATABASE `{name}`"))
                .await
                .expect("create database");
        }
        let migrated = Database::connect(container.database_url(&names[0]))
            .await
            .expect("migrated");
        let expected = Database::connect(container.database_url(&names[1]))
            .await
            .expect("expected");
        super::schema_equals_entity(&migrated, &expected).await;
        migrated.close().await.expect("close");
        expected.close().await.expect("close");
        for name in &names {
            root.execute_sql(&format!("DROP DATABASE IF EXISTS `{name}`"))
                .await
                .expect("drop database");
            container.forget_resource(name);
        }
        root.close().await.expect("close root");
    }
}
