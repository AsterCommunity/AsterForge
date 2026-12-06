//! The migration set agrees with the entity: names, identifiers, and the migrated schema on every
//! backend (schema equals entity). These need the crate-private entity, so they live here; the
//! store and the startup contract are tested through the public API in `tests/audit_table.rs`.

use aster_forge_db::schema::{ForgeStore, TableSpec};
use aster_forge_db_migration::test_support::{
    EntityTable, assert_forge_identifiers, assert_schema_equals_entities,
};
use aster_forge_db_migration::{ForgeMigrations, MigrationLockOptions, run_product_migrations};
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{Database, DatabaseConnection};

use super::{m20261204_000001_audit_logs, migrations, names};
use crate::AuditLogStore;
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

/// The set is the audit domain's, declares exactly the store's tables, and its entry names are
/// a persistent contract: changing one breaks every database that recorded it.
#[test]
fn the_set_is_the_audit_domain_with_its_entries() {
    let set = migrations();
    assert_eq!(set.domain(), &crate::DOMAIN);
    assert_eq!(set.domain().to_string(), "com.astercosm.forge.audit");
    assert!(
        set.domain()
            .is_within(&aster_forge_db::schema::ReverseDns::new(
                "com.astercosm.forge"
            ))
    );
    assert_eq!(
        <AuditLogStore as ForgeStore>::DOMAIN,
        crate::DOMAIN,
        "the store and the set share one domain constant"
    );
    assert_eq!(
        m20261204_000001_audit_logs::ENTRY.name(),
        "m20261204_000001_audit_logs"
    );
    assert_eq!(m20261204_000001_audit_logs::ENTRY.table(), names::TABLE);
}

#[test]
fn every_identifier_fits_the_postgres_limit() {
    assert_forge_identifiers(&m20261204_000001_audit_logs::ENTRY);
}

/// The table as the entity describes it, plus the indexes the entry creates and the byte-wise
/// idempotency key.
fn audit_table() -> EntityTable {
    use names::{
        ACTION, ACTION_CREATED_ID_INDEX, ACTION_CREATED_USER_INDEX, ACTION_INDEX, CREATED_AT,
        CREATED_AT_INDEX, CREATED_ID_INDEX, ENTITY_TYPE, ENTITY_TYPE_CREATED_ID_INDEX, ID,
        IDEMPOTENCY_KEY, IDEMPOTENCY_KEY_INDEX, USER_CREATED_ID_INDEX, USER_ID, USER_ID_INDEX,
    };
    EntityTable::of::<entity::Entity>()
        .unique_index(IDEMPOTENCY_KEY_INDEX, &[IDEMPOTENCY_KEY])
        .binary_key(IDEMPOTENCY_KEY)
        .index(CREATED_AT_INDEX, &[CREATED_AT])
        .index(ACTION_INDEX, &[ACTION])
        .index(USER_ID_INDEX, &[USER_ID])
        .index(ACTION_CREATED_USER_INDEX, &[ACTION, CREATED_AT, USER_ID])
        .index(CREATED_ID_INDEX, &[CREATED_AT, ID])
        .index(USER_CREATED_ID_INDEX, &[USER_ID, CREATED_AT, ID])
        .index(ACTION_CREATED_ID_INDEX, &[ACTION, CREATED_AT, ID])
        .index(ENTITY_TYPE_CREATED_ID_INDEX, &[ENTITY_TYPE, CREATED_AT, ID])
}

/// A product without migrations of its own.
struct NoProduct;

impl MigratorTrait for NoProduct {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        Vec::new()
    }
}

/// Migrates `migrated` with the audit set only and compares it with the entity built on
/// `expected`.
async fn schema_equals_entity(migrated: &DatabaseConnection, expected: &DatabaseConnection) {
    run_product_migrations::<NoProduct>(
        migrated,
        ForgeMigrations::new().extend(migrations()),
        &MigrationLockOptions::new("aster-forge-audit-schema-test"),
    )
    .await
    .expect("audit migrations");
    assert_schema_equals_entities(migrated, expected, [audit_table()]).await;
}

#[tokio::test]
async fn sqlite_schema_equals_entity() {
    let directory = aster_forge_test::temp::TestTempDir::new("audit-schema");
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
        TestContainerSuite::new("aster-forge-audit-schema")
    }

    fn unique(prefix: &str) -> String {
        format!("{prefix}_{}", uuid::Uuid::new_v4().simple())
    }

    #[tokio::test]
    async fn postgres_schema_equals_entity() {
        let container = PostgresTestContainer::start(&suite()).await;
        let migrated_database = container.create_database(&unique("audit_migrated")).await;
        let expected_database = container.create_database(&unique("audit_expected")).await;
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
        let names = [unique("audit_migrated"), unique("audit_expected")];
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
