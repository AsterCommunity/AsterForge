//! The migration set agrees with the entity: names, identifiers, and the migrated schema on every
//! backend (schema equals entity); the frozen legacy builders render the shipped SQL. These need
//! the crate-private entity, so they live here; the store and the startup contract are tested
//! through the public API in `tests/mail_outbox_table.rs`.

use std::fmt::Write;

use aster_forge_db::schema::{ForgeStore, TableSpec};
use aster_forge_db_migration::test_support::{
    EntityTable, assert_forge_identifiers, assert_schema_equals_entities,
};
use aster_forge_db_migration::{ForgeMigrations, MigrationLockOptions, run_product_migrations};
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{Database, DatabaseBackend, DatabaseConnection};

use super::{legacy, m20261204_000001_mail_outbox, migrations, names};
use crate::MailOutboxStore;
use crate::store::entity;

/// The `claimed_by` column holds exactly a runtime id.
#[test]
fn claimed_by_fits_a_runtime_id() {
    assert_eq!(aster_forge_utils::id::RuntimeId::BYTES, 40);
}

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

/// The set is the mail domain's, declares exactly the store's tables, and its entry names are a
/// persistent contract: changing one breaks every database that recorded it.
#[test]
fn the_set_is_the_mail_domain_with_its_entries() {
    let set = migrations();
    assert_eq!(set.domain(), &crate::DOMAIN);
    assert_eq!(set.domain().to_string(), "com.astercosm.forge.mail");
    assert!(
        set.domain()
            .is_within(&aster_forge_db::schema::ReverseDns::new(
                "com.astercosm.forge"
            ))
    );
    assert_eq!(
        <MailOutboxStore as ForgeStore>::DOMAIN,
        crate::DOMAIN,
        "the store and the set share one domain constant"
    );
    assert_eq!(
        m20261204_000001_mail_outbox::ENTRY.name(),
        "m20261204_000001_mail_outbox"
    );
    assert_eq!(m20261204_000001_mail_outbox::ENTRY.table(), names::TABLE);
}

#[test]
fn every_identifier_fits_the_postgres_limit() {
    assert_forge_identifiers(&m20261204_000001_mail_outbox::ENTRY);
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
            legacy::create_mail_outbox_table(DatabaseBackend::Postgres)
                .to_string(PostgresQueryBuilder),
        ),
        (
            "mysql",
            legacy::create_mail_outbox_table(DatabaseBackend::MySql).to_string(MysqlQueryBuilder),
        ),
        (
            "sqlite",
            legacy::create_mail_outbox_table(DatabaseBackend::Sqlite).to_string(SqliteQueryBuilder),
        ),
    ] {
        writeln!(rendered, "-- create_mail_outbox_table {label}\n{sql}")
            .expect("write to a String");
    }
    render_all(
        &mut rendered,
        "drop_mail_outbox_table",
        &legacy::drop_mail_outbox_table(),
    );
    render_all(
        &mut rendered,
        "create_mail_outbox_due_index",
        &legacy::create_mail_outbox_due_index(),
    );
    render_all(
        &mut rendered,
        "create_mail_outbox_processing_index",
        &legacy::create_mail_outbox_processing_index(),
    );
    render_all(
        &mut rendered,
        "create_mail_outbox_sent_at_index",
        &legacy::create_mail_outbox_sent_at_index(),
    );
    assert_eq!(rendered, include_str!("legacy_schema.sql"));
    assert_eq!(legacy::MAIL_OUTBOX_TABLE, "mail_outbox");
    assert_eq!(legacy::import().target(), names::TABLE);
    assert_eq!(legacy::import().source(), legacy::MAIL_OUTBOX_TABLE);
}

/// The table as the entity describes it, plus the indexes the entry creates and the byte-wise
/// idempotency key.
fn mail_outbox_table() -> EntityTable {
    use names::{
        CREATED_AT, DUE_INDEX, IDEMPOTENCY_KEY, IDEMPOTENCY_KEY_INDEX, NEXT_ATTEMPT_AT,
        PROCESSING_INDEX, PROCESSING_STARTED_AT, SENT_AT, SENT_AT_INDEX, STATUS,
    };
    EntityTable::of::<entity::Entity>()
        .unique_index(IDEMPOTENCY_KEY_INDEX, &[IDEMPOTENCY_KEY])
        .binary_key(IDEMPOTENCY_KEY)
        .binary_key(names::CLAIMED_BY)
        .index(DUE_INDEX, &[STATUS, NEXT_ATTEMPT_AT, CREATED_AT])
        .index(
            PROCESSING_INDEX,
            &[STATUS, PROCESSING_STARTED_AT, CREATED_AT],
        )
        .index(SENT_AT_INDEX, &[SENT_AT])
}

/// A product without migrations of its own.
struct NoProduct;

impl MigratorTrait for NoProduct {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        Vec::new()
    }
}

/// Migrates `migrated` with the mail set only and compares it with the entity built on
/// `expected`.
async fn schema_equals_entity(migrated: &DatabaseConnection, expected: &DatabaseConnection) {
    run_product_migrations::<NoProduct>(
        migrated,
        ForgeMigrations::new().extend(migrations()),
        &MigrationLockOptions::new("aster-forge-mail-schema-test"),
    )
    .await
    .expect("mail migrations");
    assert_schema_equals_entities(migrated, expected, [mail_outbox_table()]).await;
}

#[tokio::test]
async fn sqlite_schema_equals_entity() {
    let directory = aster_forge_test::temp::TestTempDir::new("mail-schema");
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
    use aster_forge_test::mysql::MysqlTestContainer;
    use aster_forge_test::postgres::PostgresTestContainer;
    use aster_forge_test::suite::TestContainerSuite;
    use sea_orm_migration::sea_orm::{ConnectionTrait, Database};

    fn suite() -> TestContainerSuite {
        TestContainerSuite::new("aster-forge-mail-schema")
    }

    fn unique(prefix: &str) -> String {
        format!("{prefix}_{}", uuid::Uuid::new_v4().simple())
    }

    #[tokio::test]
    async fn postgres_schema_equals_entity() {
        let container = PostgresTestContainer::start(&suite()).await;
        let migrated_database = container.create_database(&unique("mail_migrated")).await;
        let expected_database = container.create_database(&unique("mail_expected")).await;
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
        let names = [unique("mail_migrated"), unique("mail_expected")];
        let root = Database::connect(container.root_url())
            .await
            .expect("mysql root");
        for name in &names {
            container.remember_resource(name);
            root.execute_unprepared(&format!("CREATE DATABASE `{name}`"))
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
            root.execute_unprepared(&format!("DROP DATABASE IF EXISTS `{name}`"))
                .await
                .expect("drop database");
            container.forget_resource(name);
        }
        root.close().await.expect("close root");
    }
}
