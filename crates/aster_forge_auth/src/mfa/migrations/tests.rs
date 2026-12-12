//! The migration set agrees with the entities: names, identifiers, and the migrated schema on
//! every backend (schema equals entity). These need the crate-private entities, so they live
//! here; the store and the startup contract are tested through the public API in
//! `tests/mfa.rs`.

use aster_forge_db::schema::{ForgeStore, TableSpec};

use aster_forge_db_migration::testing::{
    EntityTable, assert_forge_identifiers, assert_schema_equals_entities,
};
use aster_forge_db_migration::{
    ForgeForeignKey, ForgeMigrations, ForgeTableName, MigrationLockOptions, run_product_migrations,
};
use aster_forge_test::database::TestDatabase;
use aster_forge_utils::reverse_dns::ReverseDns;
use sea_orm_migration::prelude::*;

use super::{m20261203_000001_totp_factors, m20261203_000002_recovery_codes, migrations, names};
use crate::mfa::MfaStore;
use crate::mfa::store::entity::{recovery_code, totp_factor};

/// Every TOTP column, in table order.
const TOTP_COLUMNS: &[&str] = &[
    names::ACCOUNT_ID,
    names::SECRET_ENVELOPE,
    names::ENABLED_AT,
    names::LAST_USED_STEP,
    names::PENDING_ENVELOPE,
    names::PENDING_EXPIRES_AT,
    names::UPDATED_AT,
];

/// Every recovery-code column, in table order.
const RECOVERY_COLUMNS: &[&str] = &[
    names::ID,
    names::ACCOUNT_ID,
    names::CODE_HASH,
    names::USED_AT,
    names::CREATED_AT,
];

/// The entities carry their names as literals; the frozen entries use [`names`]. They agree.
#[test]
fn the_entities_use_the_migration_names() {
    let totp = TableSpec::of::<totp_factor::Entity>();
    assert_eq!(totp.table(), names::TOTP_TABLE);
    assert_eq!(totp.columns(), TOTP_COLUMNS, "in table order");
    let codes = TableSpec::of::<recovery_code::Entity>();
    assert_eq!(codes.table(), names::RECOVERY_TABLE);
    assert_eq!(codes.columns(), RECOVERY_COLUMNS, "in table order");
}

/// The set is the MFA domain's, its own beside the auth domain, declares exactly the store's
/// tables, and its entry names are a persistent contract.
#[test]
fn the_set_is_the_mfa_domain_with_its_entries() {
    let set = migrations();
    assert_eq!(set.domain(), &crate::mfa::MFA_DOMAIN);
    assert_eq!(set.domain().to_string(), "com.astercosm.forge.auth.mfa");
    assert!(
        set.domain()
            .is_within(&ReverseDns::new("com.astercosm.forge.auth"))
    );
    assert_eq!(<MfaStore as ForgeStore>::DOMAIN, crate::mfa::MFA_DOMAIN);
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

/// A key from `column` to the account table.
const fn account_key(name: &'static str) -> ForgeForeignKey {
    ForgeForeignKey::new(
        name,
        names::ACCOUNT_ID,
        ForgeTableName::new(crate::ACCOUNTS_TABLE),
        "id",
    )
}

fn mfa_tables() -> [EntityTable; 2] {
    [
        EntityTable::of::<totp_factor::Entity>()
            .binary_key(names::SECRET_ENVELOPE)
            .binary_key(names::PENDING_ENVELOPE)
            .foreign_key(account_key(names::TOTP_ACCOUNT_KEY)),
        EntityTable::of::<recovery_code::Entity>()
            .foreign_key(account_key(names::RECOVERY_ACCOUNT_KEY))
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

async fn schema_equals_entities(migrated: TestDatabase, expected: TestDatabase) {
    let (migrated_db, expected_db) = (migrated.connect().await, expected.connect().await);
    run_product_migrations::<NoProduct>(
        &migrated_db,
        ForgeMigrations::new()
            .extend(crate::accounts::migrations())
            .extend(migrations()),
        &MigrationLockOptions::new("aster-forge-auth-mfa-schema-test"),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("mfa migrations");
    assert_schema_equals_entities(
        &migrated_db,
        &expected_db,
        ForgeMigrations::new().extend(crate::accounts::migrations()),
        mfa_tables(),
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
        TestDatabase::sqlite("auth-mfa-schema"),
        TestDatabase::sqlite("auth-mfa-schema"),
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
        TestDatabase::postgres(suite(), "mfa_migrated").await,
        TestDatabase::postgres(suite(), "mfa_expected").await,
    )
    .await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn mysql_schema_equals_entities() {
    schema_equals_entities(
        TestDatabase::mysql(suite(), "mfa_migrated").await,
        TestDatabase::mysql(suite(), "mfa_expected").await,
    )
    .await;
}
