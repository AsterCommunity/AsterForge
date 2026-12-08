//! The migration set agrees with the entity: names, identifiers, and the migrated schema on every
//! backend (schema equals entity). These need the private entity, so they live beside it; the
//! store and the startup contract are tested through the public API in `tests/accounts.rs`.

use aster_forge_db::schema::{ForgeStore, ReverseDns, TableSpec};
use aster_forge_db_migration::test_support::{
    EntityTable, assert_forge_identifiers, assert_schema_equals_entities,
};
use aster_forge_db_migration::{ForgeMigrations, MigrationLockOptions, run_product_migrations};
use aster_forge_test::database::TestDatabase;
use sea_orm_migration::prelude::*;

use super::entity::Entity;
use crate::accounts::migrations::{m20261208_000001_accounts, migrations, names};
use crate::accounts::{ACCOUNTS_DOMAIN, AccountStore};

/// The entity carries its names as literals; the frozen entry uses [`names`]. They agree.
#[test]
fn the_entity_uses_the_migration_names() {
    let table = TableSpec::of::<Entity>();
    assert_eq!(table.table(), names::TABLE);
    assert_eq!(table.columns(), names::COLUMNS, "in table order");
}

/// The set is the accounts domain's, its own beside the auth domain, declares exactly the store's
/// table, and its entry name is a persistent contract.
#[test]
fn the_set_is_the_accounts_domain_with_its_entry() {
    let set = migrations();
    assert_eq!(set.domain(), &ACCOUNTS_DOMAIN);
    assert_eq!(
        set.domain().to_string(),
        "com.astercosm.forge.auth.accounts"
    );
    assert!(
        set.domain()
            .is_within(&ReverseDns::new("com.astercosm.forge.auth"))
    );
    assert_eq!(<AccountStore as ForgeStore>::DOMAIN, ACCOUNTS_DOMAIN);
    assert_eq!(
        <AccountStore as ForgeStore>::tables()
            .iter()
            .map(TableSpec::table)
            .collect::<Vec<_>>(),
        [names::TABLE]
    );
    assert_eq!(
        m20261208_000001_accounts::ENTRY.name(),
        "m20261208_000001_accounts"
    );
    assert_eq!(m20261208_000001_accounts::ENTRY.table(), names::TABLE);
}

#[test]
fn every_identifier_fits_the_postgres_limit() {
    assert_forge_identifiers(&m20261208_000001_accounts::ENTRY);
}

fn account_table() -> EntityTable {
    EntityTable::of::<Entity>()
        .unique_index(names::PUBLIC_ID_INDEX, &[names::PUBLIC_ID])
        .unique_index(names::USERNAME_INDEX, &[names::USERNAME])
        .unique_index(names::EMAIL_INDEX, &[names::EMAIL])
        .index(
            names::CREATED_INDEX,
            &[names::DELETED_AT, names::CREATED_AT, names::ID],
        )
        .index(
            names::STATUS_INDEX,
            &[
                names::DELETED_AT,
                names::STATUS,
                names::CREATED_AT,
                names::ID,
            ],
        )
        .binary_key(names::PUBLIC_ID)
        .binary_key(names::USERNAME)
        .binary_key(names::EMAIL)
        .binary_key(names::EMAIL_STANDING)
        .binary_key(names::PENDING_EMAIL)
        .binary_key(names::PASSWORD_HASH)
        .binary_key(names::STATUS)
}

/// A product without migrations of its own.
struct NoProduct;

impl MigratorTrait for NoProduct {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        Vec::new()
    }
}

async fn schema_equals_entities(migrated: TestDatabase, expected: TestDatabase) {
    let (migrated_db, expected_db) = (migrated.connect().await, expected.connect().await);
    run_product_migrations::<NoProduct>(
        &migrated_db,
        ForgeMigrations::new().extend(migrations()),
        &MigrationLockOptions::new("aster-forge-auth-accounts-schema-test"),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("accounts migrations");
    assert_schema_equals_entities(
        &migrated_db,
        &expected_db,
        ForgeMigrations::new(),
        [account_table()],
    )
    .await;
    migrated_db.close().await.expect("close");
    expected_db.close().await.expect("close");
    migrated.cleanup().await;
    expected.cleanup().await;
}

#[tokio::test]
async fn sqlite_schema_equals_entities() {
    schema_equals_entities(
        TestDatabase::sqlite("auth-accounts-schema"),
        TestDatabase::sqlite("auth-accounts-schema"),
    )
    .await;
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
    schema_equals_entities(
        TestDatabase::postgres(suite(), "accounts_migrated").await,
        TestDatabase::postgres(suite(), "accounts_expected").await,
    )
    .await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn mysql_schema_equals_entities() {
    schema_equals_entities(
        TestDatabase::mysql(suite(), "accounts_migrated").await,
        TestDatabase::mysql(suite(), "accounts_expected").await,
    )
    .await;
}
