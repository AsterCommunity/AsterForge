//! The scheduled task table through its public API, on every backend (`SQLite` always;
//! `PostgreSQL` and `MySQL` with `database-container-tests`). Tables are created only by this
//! crate's migrations, through `run_product_migrations`.
//!
//! - **Startup contract**: the tasks set yields a `ForgeReady` the store connects from; without
//!   it, or with a column missing, startup fails naming exactly the gap; extending the domain
//!   twice is refused before any database access; history entries the build does not know are
//!   refused as unknown.
//! - **Facade**: the `ScheduledTaskStore` round trip (ensure, claim, renew, release, complete) with
//!   its ownership fences at their boundaries, the catalog at its field limits, and the ensure's
//!   insert: no read after it, and a failure after it cannot fail the ensure (#211).
//! - **Claim races** (`claim_races`, `PostgreSQL` and `MySQL`): a claim that loses to one committed
//!   while it waits for the row, or after it read the row (`MySQL`).
//! - **Run status** (`status`): what each completion writes, read with `statuses` and `events`;
//!   a completion whose claim moved writes nothing; a claim waits for a completion holding the
//!   row (`PostgreSQL` and `MySQL`).
//! - **Test support**: `find` returns a task's row after each runtime step, and `record_run`
//!   leaves what a real run leaves (feature `test-support`).
//! - **Adoption**: the legacy `scheduled_tasks` table imported by `legacy::import()`.

#![expect(
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use aster_forge_db::ExecuteSql as _;
mod common;

use std::time::Duration;

use aster_forge_db::schema::ForgeReady;
use aster_forge_db::schema::{
    ForgeStore, SchemaCheckError, SchemaGap, SchemaPreflight, SchemaPreflightError,
};
use aster_forge_db_migration::legacy::LegacyImportOutcome;
use aster_forge_db_migration::{
    FORGE_MIGRATION_TABLE, ForgeMigrations, ForgeMigrationsAssemblyError, ForgeMigrationsError,
    run_product_migrations,
};
use aster_forge_runtime::FencedWrite;
use aster_forge_tasks::legacy::{LegacyKeyCollision, NamespaceRename, ScheduledTaskImportError};
use aster_forge_tasks::{
    DOMAIN, SCHEDULED_TASK_ID_MAX_LEN, SCHEDULED_TASK_NAME_MAX_LEN, ScheduledRunOutcome,
    ScheduledTaskCatalogEntry, ScheduledTaskClaim, ScheduledTaskClaimRenewal,
    ScheduledTaskClaimRequest, ScheduledTaskCompletion, ScheduledTaskDbStore, ScheduledTaskField,
    ScheduledTaskFieldProblem, ScheduledTaskKey, ScheduledTaskName, ScheduledTaskNameError,
    ScheduledTaskStore as _, ScheduledTaskStoreError, legacy, migrations,
};
use aster_forge_utils::reverse_dns::{REVERSE_DNS_MAX_LEN, ReverseDns};
use aster_forge_utils::time::ManualClock;
use chrono::{DateTime, Utc};
use common::{Backend, NoProduct, at, lock, migrate_tasks, recorded_connection, second_connection};
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};
use sea_orm_migration::prelude::*;

const TABLE: &str = "aster_forge_scheduled_tasks";
const NAMESPACE: ReverseDns = ReverseDns::new("com.astercosm.forge.test");
static KEY: ScheduledTaskKey = ScheduledTaskKey::new(NAMESPACE, ScheduledTaskName::new("cleanup"));
/// The legacy namespace the adoption tests rename to [`NAMESPACE`].
const LEGACY_NAMESPACE: &str = "aster_forge";
const RENAMES: &[NamespaceRename] = &[NamespaceRename::new(LEGACY_NAMESPACE, NAMESPACE)];
const CLAIM_TTL: Duration = Duration::from_secs(30);

/// A store and the clock its `ForgeReady` was made with ([`Tasks::clock`]). Every call reads the
/// clock, so a test sets it to the time the call happens at ([`Tasks::at`]); clones share the
/// store's pool and the clock.
#[derive(Clone)]
struct Tasks {
    store: ScheduledTaskDbStore,
    clock: ManualClock,
}

impl Tasks {
    /// A fresh test clock, and the process [`Clock`](aster_forge_db::clock::Clock) over it to
    /// make the `ForgeReady` with; [`Self::connect`] takes the test clock back.
    fn clock() -> (ManualClock, aster_forge_db::clock::Clock) {
        let clock = ManualClock::new(at(0, 0));
        let process = aster_forge_db::clock::Clock::new(std::sync::Arc::new(clock.clone()));
        (clock, process)
    }

    /// The store from `ready`, which was made with [`Self::clock`]'s `clock`.
    fn connect(ready: &ForgeReady, clock: ManualClock) -> Self {
        Self {
            store: ScheduledTaskDbStore::connect(ready, ()).expect("store"),
            clock,
        }
    }

    /// The store, its clock set to `at`.
    fn at(&self, at: DateTime<Utc>) -> &ScheduledTaskDbStore {
        self.clock.set(at);
        &self.store
    }
}

impl std::ops::Deref for Tasks {
    type Target = ScheduledTaskDbStore;

    fn deref(&self) -> &ScheduledTaskDbStore {
        &self.store
    }
}

fn entry() -> ScheduledTaskCatalogEntry<'static> {
    ScheduledTaskCatalogEntry {
        key: &KEY,
        display_name: "Cleanup",
    }
}

fn request(owner_id: &aster_forge_utils::id::RuntimeId) -> ScheduledTaskClaimRequest<'_> {
    ScheduledTaskClaimRequest {
        key: &KEY,
        owner_id,
        claim_ttl: CLAIM_TTL,
    }
}

fn long(prefix: &str, length: usize) -> String {
    let mut value = prefix.to_owned();
    while value.len() < length {
        value.push('x');
    }
    value
}

async fn has_table(db: &DatabaseConnection, table: &str) -> bool {
    SchemaManager::new(db)
        .has_table(table)
        .await
        .expect("table check")
}

async fn count_rows(db: &DatabaseConnection, table: &str) -> i64 {
    db.query_one_raw(Statement::from_string(
        db.get_database_backend(),
        format!("SELECT COUNT(*) FROM {table}"),
    ))
    .await
    .expect("count")
    .expect("row")
    .try_get_by_index::<i64>(0)
    .expect("count value")
}

/// One text column of the row `task_id`, as the database stores it.
async fn column(db: &DatabaseConnection, task_id: &str, name: &str) -> Option<String> {
    let backend = db.get_database_backend();
    let (sql, text) = match backend {
        DatabaseBackend::Postgres => ("$1", "TEXT"),
        DatabaseBackend::MySql => ("?", "CHAR"),
        _ => ("?", "TEXT"),
    };
    db.query_one_raw(Statement::from_sql_and_values(
        backend,
        format!("SELECT CAST({name} AS {text}) FROM {TABLE} WHERE task_id = {sql}"),
        [task_id.into()],
    ))
    .await
    .expect("column")
    .expect("row")
    .try_get_by_index::<Option<String>>(0)
    .expect("text")
}

async fn store_on(db: &DatabaseConnection) -> Tasks {
    let (clock, process) = Tasks::clock();
    Tasks::connect(&migrate_tasks(db, process).await.expect("migrate"), clock)
}

// --- Startup contract -------------------------------------------------------------------------

// --- Facade -----------------------------------------------------------------------------------

// --- Adoption of the legacy table -------------------------------------------------------------

// --- The insert (#211) --------------------------------------------------------------------------

// --- Backends -----------------------------------------------------------------------------------

async fn contract(backend: Backend) {
    the_tasks_set_makes_the_store_ready(backend).await;
    without_the_tasks_set_the_table_is_missing(backend).await;
    a_dropped_column_fails_startup_with_that_column(backend).await;
    extending_tasks_twice_is_refused(backend).await;
    unknown_tasks_history_is_refused(backend).await;
    the_store_round_trip(backend).await;
    claim_expiry_is_the_exact_takeover_boundary(backend).await;
    claims::claim_and_renew_refuse_unstorable_expiries_without_writing(backend).await;
    catalog_limits_and_distinct_keys(backend).await;
    store_calls_run_the_fewest_statements(backend).await;
    an_ensure_that_loses_the_first_insert_succeeds(backend).await;
    a_failure_after_the_insert_cannot_fail_the_ensure(backend).await;
    find_reads_each_step_of_a_task(backend).await;
    record_run_matches_a_real_run(backend).await;
    record_run_waits_for_a_due_free_task(backend).await;
    status::the_run_status_follows_each_completion(backend).await;
    status::a_completion_whose_claim_moved_writes_nothing(backend).await;
    status::an_odd_severity_reads_as_failed(backend).await;
    upkeep::the_tasks_upkeep_deletes_events_past_the_retention(backend).await;
    upkeep::the_tasks_upkeep_purges_the_schedulers_events_whatever_the_queues_namespace(backend)
        .await;
    adoption_on_a_fresh_install(backend).await;
    adoption_keeps_the_next_run(backend).await;
    adoption_refuses_unplaceable_rows(backend).await;
    adoption_refuses_bad_renames(backend).await;
    adoption_resumes_after_the_rename(backend).await;
    leased::claim_ttl_bounds_are_checked_at_construction(backend).await;
    leased::the_leader_runs_its_workers_and_releases_the_lease(backend).await;
    leased::a_healthy_standby_is_ready_and_a_failing_store_is_not(backend).await;
    leased::a_leader_whose_store_fails_stops_and_is_not_ready(backend).await;
    leased::a_leader_taken_over_stops_and_stands_by(backend).await;
}

#[tokio::test]
async fn sqlite_scheduled_task_table() {
    contract(Backend::Sqlite).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn postgres_scheduled_task_table() {
    contract(Backend::Postgres).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn mysql_scheduled_task_table() {
    contract(Backend::MySql).await;
}

/// The store's domain is the set's: the one constant.
#[test]
fn the_store_and_the_set_share_the_domain() {
    assert_eq!(<ScheduledTaskDbStore as ForgeStore>::DOMAIN, DOMAIN);
    assert_eq!(migrations().domain(), &DOMAIN);
}

/// The release schema snapshot of the scheduled task table
/// (`schema/<backend>/aster_forge_scheduled_tasks.sql`, #169): it matches what the set creates,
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

/// The runtime id of test owner `name`: `runtime-`, the hex of `name`'s bytes, zero-padded to 32
/// digits (names up to 16 bytes), so distinct names are distinct ids.
fn owner(name: &str) -> aster_forge_utils::id::RuntimeId {
    let hex: String = name
        .bytes()
        .flat_map(|byte| [byte >> 4, byte & 0x0f])
        .filter_map(|nibble| char::from_digit(u32::from(nibble), 16))
        .collect();
    assert!(hex.len() <= 32, "test owner name too long: {name}");
    aster_forge_utils::id::RuntimeId::parse(&format!("runtime-{hex:0<32}"))
        .expect("a valid runtime id")
}

#[path = "scheduled_task_table/adoption.rs"]
mod adoption;
#[cfg(feature = "database-container-tests")]
#[path = "scheduled_task_table/claim_races.rs"]
mod claim_races;
#[path = "scheduled_task_table/claims.rs"]
mod claims;
#[path = "scheduled_task_table/ensure.rs"]
mod ensure;
#[path = "scheduled_task_table/leased.rs"]
mod leased;
#[path = "scheduled_task_table/snapshot.rs"]
mod snapshot;
#[path = "scheduled_task_table/startup.rs"]
mod startup;
#[path = "scheduled_task_table/status.rs"]
mod status;
#[path = "scheduled_task_table/upkeep.rs"]
mod upkeep;

use adoption::{
    adoption_keeps_the_next_run, adoption_on_a_fresh_install, adoption_refuses_bad_renames,
    adoption_refuses_unplaceable_rows, adoption_resumes_after_the_rename,
};
use claims::{
    catalog_limits_and_distinct_keys, claim_expiry_is_the_exact_takeover_boundary,
    the_store_round_trip,
};
use ensure::{
    a_failure_after_the_insert_cannot_fail_the_ensure,
    an_ensure_that_loses_the_first_insert_succeeds, store_calls_run_the_fewest_statements,
};
use snapshot::{
    find_reads_each_step_of_a_task, record_run_matches_a_real_run,
    record_run_waits_for_a_due_free_task,
};
use startup::{
    a_dropped_column_fails_startup_with_that_column, extending_tasks_twice_is_refused,
    the_tasks_set_makes_the_store_ready, unknown_tasks_history_is_refused,
    without_the_tasks_set_the_table_is_missing,
};
