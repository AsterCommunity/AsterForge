//! The system config table through its public API, on every backend (`SQLite` always;
//! `PostgreSQL` and `MySQL` with `database-container-tests`). Tables are created only by this
//! crate's migrations, through `run_product_migrations`.
//!
//! - **Startup contract**: the config set yields a `ForgeReady` the store connects from; without
//!   it, or with a column missing, startup fails naming exactly the gap; extending the domain
//!   twice is refused before any database access; history entries the build does not know are
//!   refused as unknown.
//! - **Facade**: a round trip at the field limits, seeding, pages, audiences, rewrites, deletes
//!   and rollbacks; keys compared byte for byte on every backend.
//! - **Reads in a transaction**: `find_in` and `list_all_in` see the transaction's own writes
//!   and never wait for its connection (`SQLite`'s one writer connection included); the
//!   test-support `delete_any` deletes system rows too.
//! - **Locks (#172 D3)**: a second holder of a key's lock, on another connection (a second pool
//!   on the same file for `SQLite`), waits until the first commits and then reads what it
//!   committed; with a short lock wait it fails with a retryable lock timeout instead.
//! - **Write boundary**: a product service checks the value through the registry (the store
//!   takes only what the registry made, #522), writes and audits in one transaction, then updates its snapshot and publishes the reload; every failure before the
//!   commit leaves the table, the snapshot, the audit and the notifications unchanged.
//! - **Adoption** of the legacy `system_config` table (`adoption`).
//! - **Schema snapshot** of the released entries.
#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use aster_forge_db::ExecuteSql as _;
#[path = "system_config_table/adoption.rs"]
mod adoption;
mod common;
#[cfg(feature = "database-container-tests")]
#[path = "system_config_table/inserted_rows.rs"]
mod inserted_rows;
#[cfg(feature = "database-container-tests")]
#[path = "system_config_table/interleavings.rs"]
mod interleavings;

use std::fmt::Write as _;
use std::time::Duration;

use aster_forge_api::{IdCursor, PageLimit};
use aster_forge_config::system::config_value_audit_string;
use aster_forge_config::{
    ConfigCoreError, ConfigNotificationError, ConfigValueProblem,
    system::{
        ConfigAudience, ConfigChangeNotifier, ConfigNotification, ConfigReloadMessage,
        ConfigSensitivity, ConfigSource, ConfigValue, ConfigValueLookup, ConfigValueType,
        ConfigVisibility, DOMAIN, InMemoryConfigNotifier, PublishedReloads,
        SYSTEM_CONFIG_PAGE_MAX_LIMIT, SYSTEM_CONFIG_VALUE_MAX_BYTES, SeedReport, Seeded,
        StorageValue, SyncConfigSnapshot, SyncRuntimeConfig, SystemConfigEntry, SystemConfigStore,
        SystemConfigStoreConfig, SystemConfigStoreError, SystemConfigUpsert, ValueRewrite,
        migrations,
    },
};
use aster_forge_db::DbError;
use aster_forge_db::schema::{
    ForgeStore, SchemaCheckError, SchemaGap, SchemaPreflight, SchemaPreflightError,
};
use aster_forge_db::testing::lock_wait::{
    Session, assert_contends, short_lock_waits, wait_for_lock_waiter,
};
use aster_forge_db::transaction::{self, with_transaction};
use aster_forge_db_migration::{
    FORGE_MIGRATION_TABLE, ForgeMigrations, ForgeMigrationsAssemblyError, ForgeMigrationsError,
    run_product_migrations,
};
use aster_forge_utils::setting::{Bounded, Bounds, DurationBounds};
use common::{Backend, NoProduct, lock, migrate_config, second_connection};
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};
use sea_orm_migration::SchemaManager;
use tokio::sync::oneshot;

const TABLE: &str = "aster_forge_system_config";
/// How long a coordinated two-connection scenario may take before the test fails.
const COORDINATION_TIMEOUT: Duration = Duration::from_mins(1);

// --- Registries -------------------------------------------------------------------------------

/// The test setting's range: 1 to 60 seconds.
enum TtlBounds {}
impl Bounds for TtlBounds {
    const MIN: u64 = 1;
    const MAX: u64 = 60;
    const NAME: &'static str = "ttl (seconds)";
}
impl DurationBounds for TtlBounds {}

/// The dependency validator's own refusal.
#[derive(Debug, thiserror::Error)]
#[error("requires enabled=true")]
struct RequiresEnabled;

fn require_enabled(
    lookup: &dyn ConfigValueLookup<WriteRegistry>,
    key: &str,
    _: &str,
) -> aster_forge_config::Result<()> {
    if !matches!(ENABLED.read(lookup), Ok(true)) {
        return Err(ConfigCoreError::rejected_value(key, RequiresEnabled));
    }
    Ok(())
}

aster_forge_config::define_config_registry! {
    static WRITE_REGISTRY: ConfigRegistry<WriteRegistry> = [WriteSettings];
}
aster_forge_config::define_config_group! {
    group WriteSettings: ConfigGroup<WriteRegistry>;
    /// A sensitive bounded number with a dependency on `enabled`: the write boundary's subject.
    /// Its rows are written by the tests, never seeded.
    const TTL_SETTING: Bounded<TtlBounds> = ("ttl", Bounded::secs::<5>)
        .sensitive()
        .validated_with(require_enabled);
    const RESTART_TTL_SETTING: Bounded<TtlBounds> = ("restart_ttl", Bounded::secs::<5>)
        .sensitive()
        .validated_with(require_enabled)
        .restart_required();
    /// The switch the dependency reads.
    const ENABLED: bool = ("enabled", || false);
}
const WRITE_CONFIG: SystemConfigStoreConfig = SystemConfigStoreConfig::new(&WRITE_REGISTRY, &[]);

fn site_name() -> String {
    "Aster".to_owned()
}

aster_forge_config::define_config_registry! {
    /// Plain seeded definitions, and a deprecated key the seeding deletes.
    static SEED_REGISTRY: ConfigRegistry<SeedRegistry> = [SeedSettings];
}
aster_forge_config::define_config_group! {
    group SeedSettings: ConfigGroup<SeedRegistry>;
    const SITE_NAME_SETTING: String = ("site_name", site_name)
        .in_category("site")
        .described("The site name")
        .visible_to(ConfigVisibility::Public);
    const SITE_SECRET_SETTING: String = ("site_secret", site_name)
        .in_category("site")
        .described("A secret")
        .sensitive();
}
const SEED_CONFIG: SystemConfigStoreConfig =
    SystemConfigStoreConfig::new(&SEED_REGISTRY, &["retired_key"]);

// --- Helpers ----------------------------------------------------------------------------------

/// What the seed registry makes of `value` under `key` through the one write entry: a registered
/// key's checked value or a custom key's value.
fn seed_value(key: &str, value: &str) -> StorageValue {
    SEED_REGISTRY
        .value_to_storage_for_key(
            &SEED_REGISTRY.lookup(std::collections::HashMap::<String, String>::new()),
            key,
            &ConfigValue::from(value),
        )
        .expect("the seed registry takes the value")
}

fn upsert(value: &StorageValue) -> SystemConfigUpsert {
    SystemConfigUpsert {
        value: value.clone(),
        visibility: None,
        sensitivity: None,
        updated_by: None,
    }
}

/// The store over `database`, connected from the config set's startup.
async fn migrated(db: &DatabaseConnection, config: SystemConfigStoreConfig) -> SystemConfigStore {
    let ready = migrate_config(
        db,
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("migrate");
    SystemConfigStore::connect(&ready, config).expect("store")
}

async fn has_table(db: &DatabaseConnection, table: &str) -> bool {
    SchemaManager::new(db)
        .has_table(table)
        .await
        .expect("table check")
}

/// `sql` with `?` placeholders, numbered for `PostgreSQL`.
fn placeholders(backend: DatabaseBackend, sql: &str) -> String {
    if backend != DatabaseBackend::Postgres {
        return sql.to_owned();
    }
    let mut numbered = String::with_capacity(sql.len());
    let mut index = 0;
    for character in sql.chars() {
        if character == '?' {
            index += 1;
            write!(numbered, "${index}").expect("write to a string");
        } else {
            numbered.push(character);
        }
    }
    numbered
}

// --- Startup contract -------------------------------------------------------------------------

// --- Facade -----------------------------------------------------------------------------------

// --- Locks (#172 D3) --------------------------------------------------------------------------

const LOCKED_KEY: &str = "custom.limit";

// --- Write boundary ---------------------------------------------------------------------------

// --- Backends -----------------------------------------------------------------------------------

async fn contract(backend: Backend) {
    the_config_set_makes_the_store_ready(backend).await;
    without_the_config_set_the_table_is_missing(backend).await;
    a_dropped_column_fails_startup_with_that_column(backend).await;
    extending_config_twice_is_refused(backend).await;
    unknown_config_history_is_refused(backend).await;
    facade_round_trip(backend).await;
    seeding_pages_and_audiences(backend).await;
    page_limits_at_the_cap(backend).await;
    the_total_and_the_page_share_one_snapshot(backend).await;
    transactional_writes(backend).await;
    ensure_system_value_if_missing_in(backend).await;
    keys_compare_byte_for_byte(backend).await;
    values_stop_at_the_cap_on_every_backend(backend).await;
    every_write_path_stops_at_the_cap(backend).await;
    reads_in_a_transaction_see_its_writes(backend).await;
    delete_any_removes_any_row(backend).await;
    a_second_holder_waits_and_reads_the_committed_value(backend).await;
}

/// The write-boundary scenarios, on one migrated database.
async fn write_boundary(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = migrated(&db, WRITE_CONFIG).await;
    writes_are_verbatim(&db, &store).await;
    validation_failures_change_nothing(&db, &store).await;
    failures_stay_inside_the_transaction(&db, &store).await;
    audit_redaction_follows_the_saved_row(&db, &store).await;
    committed_writes_update_the_snapshot_then_publish(&db, &store).await;
    db.close().await.expect("close");
    database.cleanup().await;
}

async fn legacy_adoption(backend: Backend) {
    let (database, db) = backend.open().await;
    adoption::adoption(&database, &db).await;
    db.close().await.expect("close");
    database.cleanup().await;
}

async fn revalidation(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = migrated(&db, revalidation::REVALIDATION_CONFIG).await;
    revalidation::revalidation(&db, &store).await;
    db.close().await.expect("close");
    database.cleanup().await;
}

async fn every_scenario(backend: Backend) {
    contract(backend).await;
    write_boundary(backend).await;
    revalidation(backend).await;
    legacy_adoption(backend).await;
}

#[tokio::test]
async fn sqlite_system_config_table() {
    every_scenario(Backend::Sqlite).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn postgres_system_config_table() {
    every_scenario(Backend::Postgres).await;
    interleavings::interleavings(Backend::Postgres).await;
    revalidation::concurrent_dependency_writes_are_serialized(Backend::Postgres).await;
    revalidation::concurrent_first_dependency_writes_create_the_lock_row_once(Backend::Postgres)
        .await;
    revalidation::lock_key_in_takes_the_dependency_lock_for_validated_keys(Backend::Postgres).await;
    inserted_rows::inserted_rows(Backend::Postgres).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn mysql_system_config_table() {
    every_scenario(Backend::MySql).await;
    interleavings::interleavings(Backend::MySql).await;
    revalidation::concurrent_dependency_writes_are_serialized(Backend::MySql).await;
    revalidation::concurrent_first_dependency_writes_create_the_lock_row_once(Backend::MySql).await;
    revalidation::lock_key_in_takes_the_dependency_lock_for_validated_keys(Backend::MySql).await;
    inserted_rows::inserted_rows(Backend::MySql).await;
}

/// The store's domain is the set's: the one constant.
#[test]
fn the_store_and_the_set_share_the_domain() {
    assert_eq!(<SystemConfigStore as ForgeStore>::DOMAIN, DOMAIN);
    assert_eq!(migrations().domain(), &DOMAIN);
}

/// The release schema snapshot of the system config table
/// (`schema/<backend>/aster_forge_system_config.sql`, #169): it matches what the set creates,
/// and released entries never change. Regenerate with `ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1`.
async fn schema_snapshot(backend: Backend) {
    let (current, current_db) = backend.open().await;
    let (released, released_db) = backend.open().await;
    aster_forge_db_migration::testing::assert_schema_snapshot(
        &current_db,
        &released_db,
        aster_forge_db_migration::ForgeMigrations::new(),
        [migrations()],
        std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/schema")),
    )
    .await;
    current_db.close().await.expect("close");
    current.cleanup().await;
    released_db.close().await.expect("close");
    released.cleanup().await;
}

#[tokio::test]
async fn sqlite_schema_snapshot() {
    schema_snapshot(Backend::Sqlite).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn postgres_schema_snapshot() {
    schema_snapshot(Backend::Postgres).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn mysql_schema_snapshot() {
    schema_snapshot(Backend::MySql).await;
}

#[path = "system_config_table/boundary.rs"]
mod boundary;
#[path = "system_config_table/facade.rs"]
mod facade;
#[path = "system_config_table/locking.rs"]
mod locking;
#[path = "system_config_table/reads.rs"]
mod reads;
#[path = "system_config_table/revalidation.rs"]
mod revalidation;
#[path = "system_config_table/store.rs"]
mod store;

use boundary::{
    audit_redaction_follows_the_saved_row, committed_writes_update_the_snapshot_then_publish,
    failures_stay_inside_the_transaction, validation_failures_change_nothing, writes_are_verbatim,
};
use facade::{
    ensure_system_value_if_missing_in, every_write_path_stops_at_the_cap, facade_round_trip,
    keys_compare_byte_for_byte, page_limits_at_the_cap, seeding_pages_and_audiences,
    the_total_and_the_page_share_one_snapshot, transactional_writes,
    values_stop_at_the_cap_on_every_backend,
};
use locking::a_second_holder_waits_and_reads_the_committed_value;
use reads::{delete_any_removes_any_row, reads_in_a_transaction_see_its_writes};
use store::{
    a_dropped_column_fails_startup_with_that_column, extending_config_twice_is_refused,
    the_config_set_makes_the_store_ready, unknown_config_history_is_refused,
    without_the_config_set_the_table_is_missing,
};
