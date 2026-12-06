//! The migration set agrees with the entities: names, identifiers, and the migrated schema on
//! every backend (schema equals entity). These need the crate-private entities, so they live
//! here; the stores and the startup contract are tested through the public API in
//! `tests/verification.rs` and `tests/cooldown.rs`.

#[cfg(feature = "database-container-tests")]
use aster_forge_db::ExecuteSql as _;
use aster_forge_db::schema::{ForgeStore, TableSpec};
use aster_forge_db_migration::test_support::{
    EntityTable, assert_forge_identifiers, assert_schema_equals_entities,
};
use aster_forge_db_migration::{ForgeMigrations, MigrationLockOptions, run_product_migrations};
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{Database, DatabaseConnection};

use super::{
    m20261203_000001_verification_tokens, m20261203_000002_verification_cooldowns, migrations,
    names,
};
use crate::verification::cooldown::entity as cooldown;
use crate::verification::store::entity;
use crate::verification::{CooldownStore, VerificationTokenStore};

/// The entities carry their names as literals; the frozen entries use [`names`]. They agree.
#[test]
fn the_entities_use_the_migration_names() {
    let table = TableSpec::of::<entity::Entity>();
    assert_eq!(table.table(), names::TABLE);
    assert_eq!(table.columns(), names::COLUMNS, "in table order");
    let table = TableSpec::of::<cooldown::Entity>();
    assert_eq!(table.table(), names::COOLDOWN_TABLE);
    assert_eq!(table.columns(), names::COOLDOWN_COLUMNS, "in table order");
}

/// The set is the auth domain's, both stores belong to it, and its entry names are a persistent
/// contract.
#[test]
fn the_set_is_the_auth_domain_with_its_entries() {
    let set = migrations();
    assert_eq!(set.domain(), &crate::DOMAIN);
    assert_eq!(set.domain().to_string(), "com.astercosm.forge.auth");
    assert_eq!(
        <VerificationTokenStore as ForgeStore>::DOMAIN,
        crate::DOMAIN
    );
    assert_eq!(<CooldownStore as ForgeStore>::DOMAIN, crate::DOMAIN);
    assert_eq!(
        m20261203_000001_verification_tokens::ENTRY.name(),
        "m20261203_000001_verification_tokens"
    );
    assert_eq!(
        m20261203_000001_verification_tokens::ENTRY.table(),
        names::TABLE
    );
    assert_eq!(
        m20261203_000002_verification_cooldowns::ENTRY.name(),
        "m20261203_000002_verification_cooldowns"
    );
    assert_eq!(
        m20261203_000002_verification_cooldowns::ENTRY.table(),
        names::COOLDOWN_TABLE
    );
}

#[test]
fn every_identifier_fits_the_postgres_limit() {
    assert_forge_identifiers(&m20261203_000001_verification_tokens::ENTRY);
    assert_forge_identifiers(&m20261203_000002_verification_cooldowns::ENTRY);
}

fn tables() -> [EntityTable; 2] {
    [
        EntityTable::of::<entity::Entity>()
            .unique_index(names::TOKEN_HASH_INDEX, &[names::TOKEN_HASH])
            .index(names::EXPIRES_AT_INDEX, &[names::EXPIRES_AT])
            .binary_key(names::SUBJECT)
            .binary_key(names::PURPOSE)
            .binary_key(names::KIND)
            .binary_key(names::TOKEN_HASH)
            .binary_key(names::ISSUE_ID),
        EntityTable::of::<cooldown::Entity>()
            .index(names::AVAILABLE_AT_INDEX, &[names::AVAILABLE_AT])
            .binary_key(names::PURPOSE)
            .binary_key(names::SUBJECT_DIGEST),
    ]
}

/// A product without migrations of its own.
struct NoProduct;

impl MigratorTrait for NoProduct {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        Vec::new()
    }
}

async fn schema_equals_entities(migrated: &DatabaseConnection, expected: &DatabaseConnection) {
    run_product_migrations::<NoProduct>(
        migrated,
        ForgeMigrations::new().extend(migrations()),
        &MigrationLockOptions::new("aster-forge-auth-verification-schema-test"),
    )
    .await
    .expect("verification migrations");
    assert_schema_equals_entities(migrated, expected, tables()).await;
}

#[tokio::test]
async fn sqlite_schema_equals_entities() {
    let directory = aster_forge_test::temp::TestTempDir::new("auth-verification-schema");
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
    schema_equals_entities(&migrated, &expected).await;
    migrated.close().await.expect("close");
    expected.close().await.expect("close");
}

#[cfg(feature = "database-container-tests")]
fn suite() -> &'static aster_forge_test::suite::TestContainerSuite {
    static SUITE: std::sync::OnceLock<aster_forge_test::suite::TestContainerSuite> =
        std::sync::OnceLock::new();
    SUITE.get_or_init(|| aster_forge_test::suite::TestContainerSuite::new("aster-forge-auth"))
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn postgres_schema_equals_entities() {
    let container = aster_forge_test::postgres::PostgresTestContainer::start(suite()).await;
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let migrated = container
        .create_database(&format!("tokens_migrated_{suffix}"))
        .await;
    let expected = container
        .create_database(&format!("tokens_expected_{suffix}"))
        .await;
    let (migrated_db, expected_db) = (migrated.connect().await, expected.connect().await);
    schema_equals_entities(&migrated_db, &expected_db).await;
    migrated_db.close().await.expect("close");
    expected_db.close().await.expect("close");
    migrated.cleanup().await;
    expected.cleanup().await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn mysql_schema_equals_entities() {
    let container = aster_forge_test::mysql::MysqlTestContainer::start(suite()).await;
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let names = [
        format!("tokens_migrated_{suffix}"),
        format!("tokens_expected_{suffix}"),
    ];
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
        .expect("mysql");
    let expected = Database::connect(container.database_url(&names[1]))
        .await
        .expect("mysql");
    schema_equals_entities(&migrated, &expected).await;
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
