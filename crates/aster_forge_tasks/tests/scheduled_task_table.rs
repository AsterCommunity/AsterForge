//! The scheduled task table through its public API, on every backend (`SQLite` always;
//! `PostgreSQL` and `MySQL` with `database-container-tests`). Tables are created only by this
//! crate's migrations, through `run_product_migrations`.
//!
//! - **Startup contract**: the tasks set yields a `ForgeReady` the store connects from; without
//!   it, or with a column missing, startup fails naming exactly the gap; extending the domain
//!   twice is refused before any database access; history entries the build does not know are
//!   refused as unknown.
//! - **Facade**: the `ScheduledTaskStore` round trip (ensure, claim, renew, release, complete) with
//!   its ownership fences at their boundaries, and the catalog at its field limits.
//! - **Adoption**: the legacy `scheduled_tasks` table imported by `legacy::import()`.

mod common;

use std::time::Duration;

use aster_forge_db::schema::{
    ForgeStore, SchemaCheckError, SchemaGap, SchemaPreflight, SchemaPreflightError,
};
use aster_forge_db_migration::{
    FORGE_MIGRATION_TABLE, ForgeMigrations, ForgeMigrationsAssemblyError, ForgeMigrationsError,
    run_product_migrations,
};
use aster_forge_tasks::{
    DOMAIN, ScheduledTaskCatalogEntry, ScheduledTaskClaim, ScheduledTaskClaimRenewal,
    ScheduledTaskClaimRequest, ScheduledTaskCompletion, ScheduledTaskDbStore, ScheduledTaskField,
    ScheduledTaskFieldProblem, ScheduledTaskStore, ScheduledTaskStoreError, legacy, migrations,
};
use chrono::{DateTime, Utc};
use common::{Backend, NoProduct, TestDatabase, at, lock, migrate_tasks};
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};
use sea_orm_migration::prelude::*;

const TABLE: &str = "aster_forge_scheduled_tasks";
const NAMESPACE: &str = "aster_forge";
const TASK: &str = "cleanup";
const CLAIM_TTL: Duration = Duration::from_secs(30);

fn entry(first_run_at: DateTime<Utc>) -> ScheduledTaskCatalogEntry<'static> {
    ScheduledTaskCatalogEntry {
        namespace: NAMESPACE,
        task_name: TASK,
        display_name: "Cleanup",
        first_run_at,
    }
}

fn request(owner_id: &str, now: DateTime<Utc>) -> ScheduledTaskClaimRequest<'_> {
    ScheduledTaskClaimRequest {
        namespace: NAMESPACE,
        task_name: TASK,
        owner_id,
        now,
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

async fn store_on(database: &TestDatabase) -> ScheduledTaskDbStore {
    ScheduledTaskDbStore::connect(&migrate_tasks(&database.db).await.expect("migrate"))
        .expect("store")
}

// --- Startup contract -------------------------------------------------------------------------

/// An empty database plus the tasks set gives a `ForgeReady` the store connects from, and the
/// store works; a runtime that runs no migrations gets the same proof from the preflight.
async fn the_tasks_set_makes_the_store_ready(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let ready = migrate_tasks(&database.db).await.expect("migrate");
    assert_eq!(
        ready
            .tables()
            .iter()
            .map(aster_forge_db::TableSpec::table)
            .collect::<Vec<_>>(),
        [TABLE]
    );
    let store = ScheduledTaskDbStore::connect(&ready).expect("store");
    store
        .ensure_scheduled_task(entry(Utc::now()))
        .await
        .expect("write");
    let preflight = SchemaPreflight::new(&database.db)
        .require::<ScheduledTaskDbStore>()
        .run()
        .await
        .expect("preflight");
    ScheduledTaskDbStore::connect(&preflight).expect("store from the preflight");
    database.cleanup().await;
}

/// Without the tasks set, the store refuses to connect and names exactly the missing table and
/// the domain to extend; the preflight reports the same table missing on the database.
async fn without_the_tasks_set_the_table_is_missing(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let ready = run_product_migrations::<NoProduct>(&database.db, ForgeMigrations::new(), &lock())
        .await
        .expect("no domain");
    let error = ScheduledTaskDbStore::connect(&ready).expect_err("tasks not extended");
    assert_eq!(error.domain(), &DOMAIN);
    assert_eq!(error.unverified(), [SchemaGap::Table(TABLE)]);
    assert!(
        error.store().ends_with("ScheduledTaskDbStore"),
        "{}",
        error.store()
    );
    assert!(
        error
            .to_string()
            .contains("extend `com.astercosm.forge.tasks`'s migrations"),
        "{error}"
    );

    let error = SchemaPreflight::new(&database.db)
        .require::<ScheduledTaskDbStore>()
        .run()
        .await
        .expect_err("no table");
    let SchemaPreflightError::Check(SchemaCheckError::SchemaOutdated(outdated)) = error else {
        panic!("expected a schema gap, got {error:?}");
    };
    assert_eq!(outdated.gaps(), [SchemaGap::Table(TABLE)]);
    database.cleanup().await;
}

/// A column dropped after the migrations ran fails the next startup with exactly that column.
async fn a_dropped_column_fails_startup_with_that_column(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    migrate_tasks(&database.db).await.expect("migrate");
    database
        .db
        .execute_unprepared(&format!("ALTER TABLE {TABLE} DROP COLUMN last_finished_at"))
        .await
        .expect("drop column");
    let error = migrate_tasks(&database.db).await.expect_err("column gone");
    let ForgeMigrationsError::Schema(SchemaCheckError::SchemaOutdated(outdated)) = &error else {
        panic!("expected a schema gap, got {error:?}");
    };
    assert_eq!(
        outdated.gaps(),
        [SchemaGap::Columns {
            table: TABLE,
            columns: vec!["last_finished_at"],
        }]
    );
    database.cleanup().await;
}

/// Extending the tasks domain twice is an assembly error before any database access.
async fn extending_tasks_twice_is_refused(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let error = run_product_migrations::<NoProduct>(
        &database.db,
        ForgeMigrations::new()
            .extend(migrations())
            .extend(migrations()),
        &lock(),
    )
    .await
    .expect_err("tasks twice");
    assert!(
        matches!(
            &error,
            ForgeMigrationsError::Assembly(ForgeMigrationsAssemblyError::DuplicateDomain(domain))
                if domain == &DOMAIN
        ),
        "{error:?}"
    );
    assert!(
        !has_table(&database.db, FORGE_MIGRATION_TABLE).await,
        "nothing touched the database"
    );
    assert!(!has_table(&database.db, TABLE).await);
    database.cleanup().await;
}

/// History entries this build does not know stop startup before any change: the tasks entries
/// when the domain is no longer extended, and a tasks entry from a newer build.
async fn unknown_tasks_history_is_refused(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    migrate_tasks(&database.db).await.expect("migrate");

    let error = run_product_migrations::<NoProduct>(&database.db, ForgeMigrations::new(), &lock())
        .await
        .expect_err("tasks dropped from the build");
    let ForgeMigrationsError::UnknownHistory(unknown) = &error else {
        panic!("expected unknown history, got {error:?}");
    };
    assert_eq!(
        unknown.unknown,
        ["com.astercosm.forge.tasks/m20261204_000001_scheduled_tasks"]
    );

    let future = "com.astercosm.forge.tasks/m20991231_000001_future";
    database
        .db
        .execute_raw(Statement::from_sql_and_values(
            database.backend(),
            match database.backend() {
                DatabaseBackend::Postgres => {
                    "INSERT INTO aster_forge_migrations (version, applied_at) VALUES ($1, 0)"
                }
                _ => "INSERT INTO aster_forge_migrations (version, applied_at) VALUES (?, 0)",
            },
            [future.into()],
        ))
        .await
        .expect("record a future entry");
    let error = migrate_tasks(&database.db)
        .await
        .expect_err("entry from a newer build");
    let ForgeMigrationsError::UnknownHistory(unknown) = &error else {
        panic!("expected unknown history, got {error:?}");
    };
    assert_eq!(unknown.unknown, [future]);
    database.cleanup().await;
}

// --- Facade -----------------------------------------------------------------------------------

/// Ensure, claim, renew, release, claim again, complete: each step through the trait, each fence
/// checked on both sides. Sub-microsecond `now` values exercise the backends' timestamp precision
/// in the claim-timestamp predicate.
async fn the_store_round_trip(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = store_on(&database).await;
    let now = Utc::now();
    store
        .ensure_scheduled_task(entry(now))
        .await
        .expect("catalog row");
    // Ensuring again keeps the schedule and only refreshes the display name.
    store
        .ensure_scheduled_task(ScheduledTaskCatalogEntry {
            display_name: "Cleanup v2",
            first_run_at: now + chrono::Duration::hours(1),
            ..entry(now)
        })
        .await
        .expect("refresh");
    let task_id = format!("{NAMESPACE}:{TASK}");
    assert_eq!(
        column(&database.db, &task_id, "display_name")
            .await
            .as_deref(),
        Some("Cleanup v2")
    );

    let claim = store
        .claim_scheduled_task(request("runtime-a", now))
        .await
        .expect("claim")
        .expect("due");
    assert_eq!(claim.task_id, task_id);
    assert_eq!(claim.owner_id, "runtime-a");
    assert_eq!(claim.claimed_at, now);
    assert!(
        store
            .claim_scheduled_task(request("runtime-b", now))
            .await
            .expect("claim")
            .is_none(),
        "a fresh claim blocks other runtimes"
    );

    let wrong_owner = renew_only_the_current_claim(&store, &claim, now).await;

    // Release: a stale release leaves the live claim; the owner's release keeps the firing due.
    assert!(
        !store
            .release_scheduled_task_claim(&wrong_owner, now)
            .await
            .expect("release")
    );
    assert!(
        store
            .claim_scheduled_task(request("runtime-b", now))
            .await
            .expect("claim")
            .is_none(),
        "a stale release leaves the live claim alone"
    );
    assert!(
        store
            .release_scheduled_task_claim(&claim, now)
            .await
            .expect("release")
    );
    let taken = store
        .claim_scheduled_task(request("runtime-b", now + chrono::Duration::seconds(1)))
        .await
        .expect("claim")
        .expect("released firing is claimable at once");
    assert_eq!(taken.scheduled_at, claim.scheduled_at, "next_run_at kept");
    assert!(
        !store
            .release_scheduled_task_claim(&claim, now)
            .await
            .expect("release"),
        "the old owner's late release cannot clear the new claim"
    );

    complete_only_the_current_claim(&store, &claim, taken, now).await;
    database.cleanup().await;
}

/// Renewal: a stale owner or claim timestamp matches nothing; the owner renews. Returns the
/// claim with the wrong owner, for the release checks.
async fn renew_only_the_current_claim(
    store: &ScheduledTaskDbStore,
    claim: &ScheduledTaskClaim,
    now: DateTime<Utc>,
) -> ScheduledTaskClaim {
    let mut wrong_owner = claim.clone();
    "runtime-b".clone_into(&mut wrong_owner.owner_id);
    let mut wrong_time = claim.clone();
    wrong_time.claimed_at += chrono::Duration::microseconds(1);
    for stale in [&wrong_owner, &wrong_time] {
        assert!(
            !store
                .renew_scheduled_task_claim(ScheduledTaskClaimRenewal {
                    claim: stale,
                    now: now + chrono::Duration::seconds(10),
                    claim_ttl: CLAIM_TTL,
                })
                .await
                .expect("renew")
        );
    }
    assert!(
        store
            .renew_scheduled_task_claim(ScheduledTaskClaimRenewal {
                claim,
                now: now + chrono::Duration::seconds(10),
                claim_ttl: CLAIM_TTL,
            })
            .await
            .expect("renew")
    );
    wrong_owner
}

/// Completion: only the current claim completes, and only by advancing the schedule; the
/// firing is due again exactly at the next run.
async fn complete_only_the_current_claim(
    store: &ScheduledTaskDbStore,
    superseded: &ScheduledTaskClaim,
    taken: ScheduledTaskClaim,
    now: DateTime<Utc>,
) {
    assert!(
        !store
            .complete_scheduled_task(ScheduledTaskCompletion {
                claim: superseded.clone(),
                finished_at: now + chrono::Duration::seconds(2),
                next_run_at: now + chrono::Duration::hours(1),
            })
            .await
            .expect("complete"),
        "the superseded claim cannot complete"
    );
    let not_advancing = store
        .complete_scheduled_task(ScheduledTaskCompletion {
            claim: taken.clone(),
            finished_at: now + chrono::Duration::seconds(2),
            next_run_at: taken.scheduled_at,
        })
        .await
        .expect_err("next run must advance");
    assert!(matches!(
        not_advancing,
        ScheduledTaskStoreError::InvalidEntry {
            field: ScheduledTaskField::NextRunAt,
            problem: ScheduledTaskFieldProblem::NotAfterScheduledAt,
        }
    ));
    assert!(
        store
            .complete_scheduled_task(ScheduledTaskCompletion {
                claim: taken,
                finished_at: now + chrono::Duration::seconds(2),
                next_run_at: now + chrono::Duration::hours(1),
            })
            .await
            .expect("complete")
    );
    assert!(
        store
            .claim_scheduled_task(request("runtime-a", now + chrono::Duration::minutes(30)))
            .await
            .expect("claim")
            .is_none(),
        "not due before the next run"
    );
    assert!(
        store
            .claim_scheduled_task(request("runtime-a", now + chrono::Duration::hours(1)))
            .await
            .expect("claim")
            .is_some(),
        "due exactly at the next run"
    );
}

/// The claim expiry is the exact takeover boundary: one microsecond before it the claim blocks,
/// at it another runtime takes over.
async fn claim_expiry_is_the_exact_takeover_boundary(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = store_on(&database).await;
    let now = at(0, 250_000);
    store.ensure_scheduled_task(entry(now)).await.expect("row");
    let claim = store
        .claim_scheduled_task(request("runtime-a", now))
        .await
        .expect("claim")
        .expect("due");
    let expiry = claim.claim_expires_at;
    assert_eq!(expiry, now + chrono::Duration::seconds(30));
    assert!(
        store
            .claim_scheduled_task(request(
                "runtime-b",
                expiry - chrono::Duration::microseconds(1)
            ))
            .await
            .expect("claim")
            .is_none()
    );
    let taken: ScheduledTaskClaim = store
        .claim_scheduled_task(request("runtime-b", expiry))
        .await
        .expect("claim")
        .expect("expired claim is reclaimable");
    assert_eq!(taken.owner_id, "runtime-b");
    database.cleanup().await;
}

/// The longest namespace and name, and ids that differ only in case, are distinct rows.
async fn catalog_limits_and_case(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = store_on(&database).await;
    let namespace = long("ns", 64);
    let name = long("Task", 191 - 65);
    for task_name in [name.clone(), name.to_ascii_lowercase()] {
        store
            .ensure_scheduled_task(ScheduledTaskCatalogEntry {
                namespace: &namespace,
                task_name: &task_name,
                display_name: &long("Display ", 191),
                first_run_at: at(60, 999_999),
            })
            .await
            .expect("ensure task");
        let task_id = format!("{namespace}:{task_name}");
        assert_eq!(task_id.len(), 191);
        assert_eq!(
            column(&database.db, &task_id, "display_name").await,
            Some(long("Display ", 191))
        );
    }
    assert_eq!(count_rows(&database.db, TABLE).await, 2);
    let error = store
        .ensure_scheduled_task(ScheduledTaskCatalogEntry {
            namespace: &long("ns", 65),
            task_name: "x",
            display_name: "x",
            first_run_at: at(0, 0),
        })
        .await
        .expect_err("namespace over the limit");
    assert!(matches!(
        error,
        ScheduledTaskStoreError::InvalidEntry {
            field: ScheduledTaskField::Namespace,
            problem: ScheduledTaskFieldProblem::TooLong { max_bytes: 64 },
        }
    ));
    assert_eq!(count_rows(&database.db, TABLE).await, 2, "nothing written");
    database.cleanup().await;
}

// --- Adoption of the legacy table -------------------------------------------------------------

/// A shipped product migration creating the legacy table with the frozen builders.
struct LegacyScheduledTasks;

impl MigrationName for LegacyScheduledTasks {
    fn name(&self) -> &'static str {
        "m20260101_000001_scheduled_tasks"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for LegacyScheduledTasks {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .create_table(legacy::create_scheduled_tasks_table(
                manager.get_database_backend(),
            ))
            .await?;
        manager
            .create_index(legacy::create_scheduled_tasks_namespace_name_unique_index())
            .await?;
        manager
            .create_index(legacy::create_scheduled_tasks_next_run_index())
            .await
    }
}

/// The adoption migration.
struct ImportScheduledTasks;

impl MigrationName for ImportScheduledTasks {
    fn name(&self) -> &'static str {
        "m20261204_000001_import_scheduled_tasks"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for ImportScheduledTasks {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        legacy::import().run(manager).await?;
        Ok(())
    }
}

struct PreAdoption;

impl MigratorTrait for PreAdoption {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![Box::new(LegacyScheduledTasks)]
    }
}

struct Adopted;

impl MigratorTrait for Adopted {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![
            Box::new(LegacyScheduledTasks),
            Box::new(ImportScheduledTasks),
        ]
    }
}

async fn adopt(
    db: &DatabaseConnection,
) -> Result<aster_forge_db::ForgeReady, ForgeMigrationsError> {
    run_product_migrations::<Adopted>(db, ForgeMigrations::new().extend(migrations()), &lock())
        .await
}

/// A fresh install: the legacy migration creates an empty table, the import drops it.
async fn adoption_on_a_fresh_install(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let ready = adopt(&database.db).await.expect("fresh install");
    assert!(!has_table(&database.db, "scheduled_tasks").await);
    ScheduledTaskDbStore::connect(&ready)
        .expect("store")
        .ensure_scheduled_task(entry(Utc::now()))
        .await
        .expect("write");
    database.cleanup().await;
}

/// An upgrade moves the catalog with each task's next run and drops the legacy table; the moved
/// row is claimable at its kept schedule.
async fn adoption_keeps_the_next_run(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let db = &database.db;
    PreAdoption::up(db, None).await.expect("legacy schema");
    let next_run = at(100, 5);
    let mut insert = Query::insert();
    insert
        .into_table(Alias::new("scheduled_tasks"))
        .columns(
            [
                "task_id",
                "namespace",
                "task_name",
                "display_name",
                "next_run_at",
                "created_at",
                "updated_at",
            ]
            .map(Alias::new),
        )
        .values_panic([
            format!("{NAMESPACE}:{TASK}").into(),
            NAMESPACE.into(),
            TASK.into(),
            "Legacy cleanup".into(),
            next_run.into(),
            at(0, 0).into(),
            at(0, 0).into(),
        ]);
    db.execute(&insert).await.expect("seed legacy row");
    let store = ScheduledTaskDbStore::connect(&adopt(db).await.expect("adopt")).expect("store");
    assert!(!has_table(db, "scheduled_tasks").await);
    assert_eq!(count_rows(db, TABLE).await, 1);
    assert!(
        store
            .claim_scheduled_task(request(
                "runtime-a",
                next_run - chrono::Duration::microseconds(1)
            ))
            .await
            .expect("claim")
            .is_none()
    );
    let claim = store
        .claim_scheduled_task(request("runtime-a", next_run))
        .await
        .expect("claim")
        .expect("due at the imported next run");
    assert_eq!(claim.scheduled_at, next_run);
    database.cleanup().await;
}

// --- Backends -----------------------------------------------------------------------------------

async fn contract(backend: Backend) {
    the_tasks_set_makes_the_store_ready(backend).await;
    without_the_tasks_set_the_table_is_missing(backend).await;
    a_dropped_column_fails_startup_with_that_column(backend).await;
    extending_tasks_twice_is_refused(backend).await;
    unknown_tasks_history_is_refused(backend).await;
    the_store_round_trip(backend).await;
    claim_expiry_is_the_exact_takeover_boundary(backend).await;
    catalog_limits_and_case(backend).await;
    adoption_on_a_fresh_install(backend).await;
    adoption_keeps_the_next_run(backend).await;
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
    let current = TestDatabase::new(backend).await;
    let released = TestDatabase::new(backend).await;
    aster_forge_db_migration::test_support::assert_schema_snapshot(
        &current.db,
        &released.db,
        [migrations()],
        std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/schema")),
    )
    .await;
    current.cleanup().await;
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
