//! The migration set agrees with the entities: names, identifiers, and the migrated schema on
//! every backend (schema equals entity). These need the crate-private entities, so they live
//! here; the stores and the startup contract are tested through the public API in
//! `tests/verification.rs` and `tests/cooldown.rs`.

use aster_forge_db::schema::{ForgeStore, TableSpec};
use aster_forge_db_migration::testing::{
    EntityTable, assert_forge_identifiers, assert_schema_equals_entities,
};
use aster_forge_db_migration::{ForgeMigrations, MigrationLockOptions, run_product_migrations};
use aster_forge_test::database::TestDatabase;
use sea_orm_migration::prelude::*;

use super::{
    m20261203_000001_verification_tokens, m20261203_000002_verification_cooldowns, migrations,
    names,
};
use crate::verification::cooldown::entity as cooldown;
use crate::verification::store::entity;
use crate::verification::{CooldownStore, VerificationTokenStore};

/// Every token column, in table order.
const COLUMNS: &[&str] = &[
    names::SUBJECT,
    names::PURPOSE,
    names::KIND,
    names::TOKEN_HASH,
    names::TARGET,
    names::BINDING,
    names::ATTEMPTS_LEFT,
    names::ISSUE_ID,
    names::ISSUED_AT,
    names::EXPIRES_AT,
    names::CONSUMED_AT,
];

/// Every cooldown column, in table order.
const COOLDOWN_COLUMNS: &[&str] = &[
    names::SUBJECT_DIGEST,
    names::PURPOSE,
    names::PERIOD_SECS,
    names::SLOT,
    names::AVAILABLE_AT,
];

/// The entities carry their names as literals; the frozen entries use [`names`]. They agree.
#[test]
fn the_entities_use_the_migration_names() {
    let table = TableSpec::of::<entity::Entity>();
    assert_eq!(table.table(), names::TABLE);
    assert_eq!(table.columns(), COLUMNS, "in table order");
    let table = TableSpec::of::<cooldown::Entity>();
    assert_eq!(table.table(), names::COOLDOWN_TABLE);
    assert_eq!(table.columns(), COOLDOWN_COLUMNS, "in table order");
}

/// The set is the auth domain's, both stores belong to it, and its entry names are a persistent
/// contract.
#[test]
fn the_set_is_the_auth_domain_with_its_entries() {
    let set = migrations();
    assert_eq!(set.domain(), &crate::verification::VERIFICATION_DOMAIN);
    assert_eq!(set.domain().to_string(), "com.astercosm.forge.auth");
    assert_eq!(
        <VerificationTokenStore as ForgeStore>::DOMAIN,
        crate::verification::VERIFICATION_DOMAIN
    );
    assert_eq!(
        <CooldownStore as ForgeStore>::DOMAIN,
        crate::verification::VERIFICATION_DOMAIN
    );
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

async fn schema_equals_entities(migrated: TestDatabase, expected: TestDatabase) {
    let (migrated_db, expected_db) = (migrated.connect().await, expected.connect().await);
    run_product_migrations::<NoProduct>(
        &migrated_db,
        ForgeMigrations::new().extend(migrations()),
        &MigrationLockOptions::new("aster-forge-auth-verification-schema-test"),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("verification migrations");
    assert_schema_equals_entities(&migrated_db, &expected_db, ForgeMigrations::new(), tables())
        .await;
    migrated_db.close().await.expect("close");
    expected_db.close().await.expect("close");
    migrated.cleanup().await;
    expected.cleanup().await;
}

#[tokio::test]
async fn sqlite_schema_equals_entities() {
    schema_equals_entities(
        TestDatabase::sqlite("auth-verification-schema"),
        TestDatabase::sqlite("auth-verification-schema"),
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
        TestDatabase::postgres(suite(), "verification_migrated").await,
        TestDatabase::postgres(suite(), "verification_expected").await,
    )
    .await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn mysql_schema_equals_entities() {
    schema_equals_entities(
        TestDatabase::mysql(suite(), "verification_migrated").await,
        TestDatabase::mysql(suite(), "verification_expected").await,
    )
    .await;
}
