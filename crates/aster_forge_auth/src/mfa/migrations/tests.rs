//! The migration set agrees with the entities: names, identifiers, and the migrated schema on
//! every backend (schema equals entity). These need the crate-private entities, so they live
//! here; the store and the startup contract are tested through the public API in
//! `tests/mfa.rs`.

#[cfg(feature = "database-container-tests")]
use aster_forge_db::ExecuteSql as _;
use aster_forge_db::schema::{ForgeStore, ReverseDns, TableSpec};
use aster_forge_db_migration::test_support::{
    EntityTable, assert_forge_identifiers, assert_schema_equals_entities,
};
use aster_forge_db_migration::{ForgeMigrations, MigrationLockOptions, run_product_migrations};
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{Database, DatabaseConnection};

use super::{m20261203_000001_totp_factors, m20261203_000002_recovery_codes, migrations, names};
use crate::mfa::MfaStore;
use crate::mfa::store::entity::{recovery_code, totp_factor};

/// The entities carry their names as literals; the frozen entries use [`names`]. They agree.
#[test]
fn the_entities_use_the_migration_names() {
    let totp = TableSpec::of::<totp_factor::Entity>();
    assert_eq!(totp.table(), names::TOTP_TABLE);
    assert_eq!(totp.columns(), names::TOTP_COLUMNS, "in table order");
    let codes = TableSpec::of::<recovery_code::Entity>();
    assert_eq!(codes.table(), names::RECOVERY_TABLE);
    assert_eq!(codes.columns(), names::RECOVERY_COLUMNS, "in table order");
}

/// The set is the MFA domain's, its own beside the auth domain, declares exactly the store's
/// tables, and its entry names are a persistent contract.
#[test]
fn the_set_is_the_mfa_domain_with_its_entries() {
    let set = migrations();
    assert_eq!(set.domain(), &crate::MFA_DOMAIN);
    assert_eq!(set.domain().to_string(), "com.astercosm.forge.auth.mfa");
    assert!(
        set.domain()
            .is_within(&ReverseDns::new("com.astercosm.forge.auth"))
    );
    assert_eq!(<MfaStore as ForgeStore>::DOMAIN, crate::MFA_DOMAIN);
    assert_eq!(
        m20261203_000001_totp_factors::ENTRY.name(),
        "m20261203_000001_totp_factors"
    );
    assert_eq!(
        m20261203_000001_totp_factors::ENTRY.table(),
        names::TOTP_TABLE
    );
    assert_eq!(
        m20261203_000002_recovery_codes::ENTRY.name(),
        "m20261203_000002_recovery_codes"
    );
    assert_eq!(
        m20261203_000002_recovery_codes::ENTRY.table(),
        names::RECOVERY_TABLE
    );
}

#[test]
fn every_identifier_fits_the_postgres_limit() {
    assert_forge_identifiers(&m20261203_000001_totp_factors::ENTRY);
    assert_forge_identifiers(&m20261203_000002_recovery_codes::ENTRY);
}

fn mfa_tables() -> [EntityTable; 2] {
    [
        EntityTable::of::<totp_factor::Entity>()
            .binary_key(names::SECRET_ENVELOPE)
            .binary_key(names::PENDING_ENVELOPE),
        EntityTable::of::<recovery_code::Entity>()
            .unique_index(
                names::RECOVERY_ACCOUNT_HASH_INDEX,
                &[names::ACCOUNT_ID, names::CODE_HASH],
            )
            .binary_key(names::CODE_HASH),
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
        &MigrationLockOptions::new("aster-forge-auth-mfa-schema-test"),
    )
    .await
    .expect("mfa migrations");
    assert_schema_equals_entities(migrated, expected, mfa_tables()).await;
}

#[tokio::test]
async fn sqlite_schema_equals_entities() {
    let directory = aster_forge_test::temp::TestTempDir::new("auth-mfa-schema");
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
        .create_database(&format!("mfa_migrated_{suffix}"))
        .await;
    let expected = container
        .create_database(&format!("mfa_expected_{suffix}"))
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
        format!("mfa_migrated_{suffix}"),
        format!("mfa_expected_{suffix}"),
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
