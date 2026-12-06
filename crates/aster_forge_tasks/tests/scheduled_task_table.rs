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
//! - **Adoption**: the legacy `scheduled_tasks` table imported by `legacy::import()`.

mod common;

use std::time::Duration;

use aster_forge_db::ForgeReady;
use aster_forge_db::schema::{
    ForgeStore, SchemaCheckError, SchemaGap, SchemaPreflight, SchemaPreflightError,
};
use aster_forge_db_migration::legacy::LegacyImportOutcome;
use aster_forge_db_migration::{
    FORGE_MIGRATION_TABLE, ForgeMigrations, ForgeMigrationsAssemblyError, ForgeMigrationsError,
    run_product_migrations,
};
use aster_forge_tasks::legacy::{LegacyKeyCollision, NamespaceRename, ScheduledTaskImportError};
use aster_forge_tasks::{
    DOMAIN, SCHEDULED_TASK_ID_MAX_LEN, SCHEDULED_TASK_NAME_MAX_LEN, ScheduledTaskCatalogEntry,
    ScheduledTaskClaim, ScheduledTaskClaimRenewal, ScheduledTaskClaimRequest,
    ScheduledTaskCompletion, ScheduledTaskDbStore, ScheduledTaskField, ScheduledTaskFieldProblem,
    ScheduledTaskKey, ScheduledTaskName, ScheduledTaskNameError, ScheduledTaskStore,
    ScheduledTaskStoreError, legacy, migrations,
};
use aster_forge_utils::reverse_dns::{REVERSE_DNS_MAX_LEN, ReverseDns};
use aster_forge_utils::time::ManualClock;
use chrono::{DateTime, Utc};
use common::{Backend, NoProduct, TestDatabase, at, lock, migrate_tasks};
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};
use sea_orm_migration::prelude::*;

const TABLE: &str = "aster_forge_scheduled_tasks";
const NAMESPACE: ReverseDns = ReverseDns::new("com.astercosm.forge.test");
static KEY: ScheduledTaskKey = ScheduledTaskKey::new(NAMESPACE, ScheduledTaskName::new("cleanup"));
/// The legacy namespace the adoption tests rename to [`NAMESPACE`].
const LEGACY_NAMESPACE: &str = "aster_forge";
const RENAMES: &[NamespaceRename] = &[NamespaceRename::new(LEGACY_NAMESPACE, NAMESPACE)];
const CLAIM_TTL: Duration = Duration::from_secs(30);

/// A store and the clock set on the `ForgeReady` it was connected from. Every call reads the
/// clock, so a test sets it to the time the call happens at ([`Tasks::at`]); clones share the
/// store's pool and the clock.
#[derive(Clone)]
struct Tasks {
    store: ScheduledTaskDbStore,
    clock: ManualClock,
}

impl Tasks {
    fn connect(ready: &ForgeReady) -> Self {
        let clock = ManualClock::new(at(0, 0));
        let ready = ready.clone().with_clock(std::sync::Arc::new(clock.clone()));
        Self {
            store: ScheduledTaskDbStore::connect(&ready).expect("store"),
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

async fn store_on(database: &TestDatabase) -> Tasks {
    Tasks::connect(&migrate_tasks(&database.db).await.expect("migrate"))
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
    let store = Tasks::connect(&ready);
    store
        .at(at(0, 0))
        .ensure_scheduled_task(entry())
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
/// checked on both sides. Microsecond `now` values exercise the backends' timestamp precision in
/// the claim-timestamp predicate.
async fn the_store_round_trip(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = store_on(&database).await;
    let now = at(0, 123_456);
    store
        .at(now)
        .ensure_scheduled_task(entry())
        .await
        .expect("catalog row");
    // Ensuring again, an hour later, keeps the schedule and only refreshes the display name.
    store
        .at(now + chrono::Duration::hours(1))
        .ensure_scheduled_task(ScheduledTaskCatalogEntry {
            display_name: "Cleanup v2",
            ..entry()
        })
        .await
        .expect("refresh");
    let task_id = KEY.id();
    assert_eq!(task_id, "com.astercosm.forge.test:cleanup");
    assert_eq!(
        column(&database.db, &task_id, "display_name")
            .await
            .as_deref(),
        Some("Cleanup v2")
    );

    let claim = store
        .at(now)
        .claim_scheduled_task(request(&owner("runtime-a")))
        .await
        .expect("claim")
        .expect("due");
    assert_eq!(claim.key, KEY);
    assert_eq!(claim.owner_id, owner("runtime-a"));
    assert_eq!(claim.claimed_at, now);
    assert!(
        store
            .at(now)
            .claim_scheduled_task(request(&owner("runtime-b")))
            .await
            .expect("claim")
            .is_none(),
        "a fresh claim blocks other runtimes"
    );

    let wrong_owner = renew_only_the_current_claim(&store, &claim, now).await;

    // Release: a stale release leaves the live claim; the owner's release keeps the firing due.
    assert!(
        !store
            .at(now)
            .release_scheduled_task_claim(&wrong_owner)
            .await
            .expect("release")
    );
    assert!(
        store
            .at(now)
            .claim_scheduled_task(request(&owner("runtime-b")))
            .await
            .expect("claim")
            .is_none(),
        "a stale release leaves the live claim alone"
    );
    assert!(
        store
            .at(now)
            .release_scheduled_task_claim(&claim)
            .await
            .expect("release")
    );
    let taken = store
        .at(now + chrono::Duration::seconds(1))
        .claim_scheduled_task(request(&owner("runtime-b")))
        .await
        .expect("claim")
        .expect("released firing is claimable at once");
    assert_eq!(taken.scheduled_at, claim.scheduled_at, "next_run_at kept");
    assert!(
        !store
            .at(now)
            .release_scheduled_task_claim(&claim)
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
    store: &Tasks,
    claim: &ScheduledTaskClaim,
    now: DateTime<Utc>,
) -> ScheduledTaskClaim {
    let mut wrong_owner = claim.clone();
    wrong_owner.owner_id = owner("runtime-b");
    let mut wrong_time = claim.clone();
    wrong_time.claimed_at += chrono::Duration::microseconds(1);
    for stale in [&wrong_owner, &wrong_time] {
        assert!(
            !store
                .at(now + chrono::Duration::seconds(10))
                .renew_scheduled_task_claim(ScheduledTaskClaimRenewal {
                    claim: stale,
                    claim_ttl: CLAIM_TTL,
                })
                .await
                .expect("renew")
        );
    }
    assert!(
        store
            .at(now + chrono::Duration::seconds(10))
            .renew_scheduled_task_claim(ScheduledTaskClaimRenewal {
                claim,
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
    store: &Tasks,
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
            .at(now + chrono::Duration::minutes(30))
            .claim_scheduled_task(request(&owner("runtime-a")))
            .await
            .expect("claim")
            .is_none(),
        "not due before the next run"
    );
    assert!(
        store
            .at(now + chrono::Duration::hours(1))
            .claim_scheduled_task(request(&owner("runtime-a")))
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
    store
        .at(now)
        .ensure_scheduled_task(entry())
        .await
        .expect("row");
    let claim = store
        .at(now)
        .claim_scheduled_task(request(&owner("runtime-a")))
        .await
        .expect("claim")
        .expect("due");
    let expiry = claim.claim_expires_at;
    assert_eq!(expiry, now + chrono::Duration::seconds(30));
    assert!(
        store
            .at(expiry - chrono::Duration::microseconds(1))
            .claim_scheduled_task(request(&owner("runtime-b")))
            .await
            .expect("claim")
            .is_none()
    );
    let taken: ScheduledTaskClaim = store
        .at(expiry)
        .claim_scheduled_task(request(&owner("runtime-b")))
        .await
        .expect("claim")
        .expect("expired claim is reclaimable");
    assert_eq!(taken.owner_id, owner("runtime-b"));
    database.cleanup().await;
}

/// The longest key fills the id column exactly on every backend, and keys whose parts differ
/// only in where a segment ends are distinct rows: the id is unambiguous.
async fn catalog_limits_and_distinct_keys(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = store_on(&database).await;
    let mut namespace = String::from("com.");
    while namespace.len() + 61 < REVERSE_DNS_MAX_LEN {
        namespace.push_str(&"n".repeat(60));
        namespace.push('.');
    }
    let namespace = long(&namespace, REVERSE_DNS_MAX_LEN);
    let longest = ScheduledTaskKey::new(
        ReverseDns::parse(&namespace).expect("longest namespace"),
        ScheduledTaskName::parse(&long("t", SCHEDULED_TASK_NAME_MAX_LEN)).expect("longest name"),
    );
    assert_eq!(longest.id().len(), SCHEDULED_TASK_ID_MAX_LEN);
    let split = |namespace: &'static str, name: &'static str| {
        ScheduledTaskKey::new(ReverseDns::new(namespace), ScheduledTaskName::new(name))
    };
    let keys = [
        longest,
        split("com.example.a", "b"),
        split("com.example", "a-b"),
        split("com.example_a", "b"),
    ];
    for key in &keys {
        store
            .at(at(60, 999_999))
            .ensure_scheduled_task(ScheduledTaskCatalogEntry {
                key,
                display_name: &long("Display ", 191),
            })
            .await
            .expect("ensure task");
        assert_eq!(
            column(&database.db, &key.id(), "namespace")
                .await
                .as_deref(),
            Some(key.namespace().as_str())
        );
        assert_eq!(
            column(&database.db, &key.id(), "task_name")
                .await
                .as_deref(),
            Some(key.name().as_str())
        );
        let claim = store
            .at(at(61, 0))
            .claim_scheduled_task(ScheduledTaskClaimRequest {
                key,
                owner_id: &owner("runtime-a"),
                claim_ttl: CLAIM_TTL,
            })
            .await
            .expect("claim")
            .expect("due");
        assert_eq!(&claim.key, key);
    }
    assert_eq!(count_rows(&database.db, TABLE).await, 4);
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
        legacy::import(RENAMES).run(manager).await?;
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
    Tasks::connect(&ready)
        .at(at(0, 0))
        .ensure_scheduled_task(entry())
        .await
        .expect("write");
    database.cleanup().await;
}

/// Inserts legacy rows `(task_id, namespace, task_name)`, all due at `next_run`.
async fn seed_legacy(
    db: &DatabaseConnection,
    rows: &[(&str, &str, &str)],
    next_run: DateTime<Utc>,
) {
    for (task_id, namespace, task_name) in rows {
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
                (*task_id).into(),
                (*namespace).into(),
                (*task_name).into(),
                "Legacy cleanup".into(),
                next_run.into(),
                at(0, 0).into(),
                at(0, 0).into(),
            ]);
        db.execute(&insert).await.expect("seed legacy row");
    }
}

/// The legacy rows' ids, sorted.
async fn legacy_ids(db: &DatabaseConnection) -> Vec<String> {
    db.query_all_raw(Statement::from_string(
        db.get_database_backend(),
        "SELECT task_id FROM scheduled_tasks ORDER BY task_id",
    ))
    .await
    .expect("legacy rows")
    .iter()
    .map(|row| row.try_get_by_index::<String>(0).expect("task_id"))
    .collect()
}

/// An upgrade moves the catalog to the reverse-DNS namespace with each task's next run and drops
/// the legacy table; the moved row is claimable under its new key at its kept schedule.
async fn adoption_keeps_the_next_run(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let db = &database.db;
    #[expect(
        clippy::disallowed_methods,
        reason = "seeds the pre-adoption product schema, which predates the Forge migrations"
    )]
    PreAdoption::up(db, None).await.expect("legacy schema");
    let next_run = at(100, 5);
    seed_legacy(
        db,
        &[("aster_forge:cleanup", LEGACY_NAMESPACE, "cleanup")],
        next_run,
    )
    .await;
    let store = Tasks::connect(&adopt(db).await.expect("adopt"));
    assert!(!has_table(db, "scheduled_tasks").await);
    assert_eq!(count_rows(db, TABLE).await, 1);
    assert_eq!(
        column(db, &KEY.id(), "namespace").await.as_deref(),
        Some("com.astercosm.forge.test")
    );
    assert!(
        store
            .at(next_run - chrono::Duration::microseconds(1))
            .claim_scheduled_task(request(&owner("runtime-a")))
            .await
            .expect("claim")
            .is_none()
    );
    let claim = store
        .at(next_run)
        .claim_scheduled_task(request(&owner("runtime-a")))
        .await
        .expect("claim")
        .expect("due at the imported next run");
    assert_eq!(claim.scheduled_at, next_run);
    assert_eq!(claim.key, KEY);
    database.cleanup().await;
}

/// The legacy table with its rows, the Forge table empty: the product's history holds only the
/// legacy migration.
async fn legacy_only(db: &DatabaseConnection, rows: &[(&str, &str, &str)]) {
    run_product_migrations::<PreAdoption>(db, ForgeMigrations::new().extend(migrations()), &lock())
        .await
        .expect("forge table and legacy schema");
    // A test resetting the legacy table between cases recreates it with the shipped migration.
    if !has_table(db, "scheduled_tasks").await {
        LegacyScheduledTasks
            .up(&SchemaManager::new(db))
            .await
            .expect("legacy table");
    }
    seed_legacy(db, rows, at(100, 0)).await;
}

/// Seeds a fresh legacy table with `rows`, runs the import with `renames`, and checks it was
/// refused without changing anything.
async fn refused_import(
    db: &DatabaseConnection,
    rows: &[(&str, &str, &str)],
    renames: &[NamespaceRename],
) -> ScheduledTaskImportError {
    db.execute_unprepared("DROP TABLE IF EXISTS scheduled_tasks")
        .await
        .expect("reset legacy");
    legacy_only(db, rows).await;
    let before = legacy_ids(db).await;
    let error = legacy::import(renames)
        .run(&SchemaManager::new(db))
        .await
        .expect_err("refused");
    assert_eq!(
        legacy_ids(db).await,
        before,
        "the legacy rows are unchanged"
    );
    assert_eq!(count_rows(db, TABLE).await, 0, "nothing copied");
    error
}

/// Rows the renames cannot place are refused, all of them reported, and nothing changes: rows
/// in a namespace no rename maps, an invalid legacy name, and rows that two renames would fold
/// into one key.
async fn adoption_refuses_unplaceable_rows(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let db = &database.db;
    let refused = async |rows: &[(&str, &str, &str)], renames: &[NamespaceRename]| {
        refused_import(db, rows, renames).await
    };

    let error = refused(
        &[
            ("aster_forge:cleanup", LEGACY_NAMESPACE, "cleanup"),
            ("other_b:x", "other_b", "x"),
            ("other_a:x", "other_a", "x"),
            ("other_a:y", "other_a", "y"),
        ],
        RENAMES,
    )
    .await;
    assert!(
        matches!(
            &error,
            ScheduledTaskImportError::UnmappedNamespaces { namespaces }
                if namespaces == &["other_a".to_owned(), "other_b".to_owned()]
        ),
        "{error:?}"
    );

    let error = refused(
        &[("aster_forge:Cleanup", LEGACY_NAMESPACE, "Cleanup")],
        RENAMES,
    )
    .await;
    assert!(
        matches!(
            &error,
            ScheduledTaskImportError::InvalidTaskName { task_id, error: ScheduledTaskNameError::InvalidStart }
                if task_id == "aster_forge:Cleanup"
        ),
        "{error:?}"
    );

    // Two legacy namespaces renamed onto one, each with a `cleanup`.
    let both = [
        NamespaceRename::new(LEGACY_NAMESPACE, NAMESPACE),
        NamespaceRename::new("aster_forge_old", NAMESPACE),
    ];
    let error = refused(
        &[
            ("aster_forge:cleanup", LEGACY_NAMESPACE, "cleanup"),
            ("aster_forge_old:cleanup", "aster_forge_old", "cleanup"),
            ("aster_forge_old:other", "aster_forge_old", "other"),
        ],
        &both,
    )
    .await;
    let ScheduledTaskImportError::Collisions { collisions } = &error else {
        panic!("expected collisions, got {error:?}");
    };
    assert_eq!(
        collisions,
        &[LegacyKeyCollision {
            task_id: KEY.id(),
            legacy_task_ids: vec![
                "aster_forge:cleanup".to_owned(),
                "aster_forge_old:cleanup".to_owned()
            ],
        }]
    );

    database.cleanup().await;
}

/// Renames that are ambiguous or do not fit the legacy column are refused, and nothing changes.
async fn adoption_refuses_bad_renames(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let db = &database.db;
    let refused = async |rows: &[(&str, &str, &str)], renames: &[NamespaceRename]| {
        refused_import(db, rows, renames).await
    };
    let rows = [("aster_forge:cleanup", LEGACY_NAMESPACE, "cleanup")];
    let ambiguous = [
        NamespaceRename::new(LEGACY_NAMESPACE, NAMESPACE),
        NamespaceRename::new(LEGACY_NAMESPACE, ReverseDns::new("com.astercosm.other")),
    ];
    assert!(matches!(
        refused(&rows, &ambiguous).await,
        ScheduledTaskImportError::AmbiguousRename {
            legacy: LEGACY_NAMESPACE
        }
    ));
    let chained = [
        NamespaceRename::new(LEGACY_NAMESPACE, NAMESPACE),
        NamespaceRename::new(
            "com.astercosm.forge.test",
            ReverseDns::new("com.astercosm.other"),
        ),
    ];
    assert!(matches!(
        refused(&rows, &chained).await,
        ScheduledTaskImportError::AmbiguousRename {
            legacy: "com.astercosm.forge.test"
        }
    ));
    // 65 bytes: valid reverse DNS, longer than the legacy namespace column.
    let too_long = [NamespaceRename::new(
        LEGACY_NAMESPACE,
        ReverseDns::new("com.aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
    )];
    assert!(matches!(
        refused(&rows, &too_long).await,
        ScheduledTaskImportError::RenameTooLong {
            legacy: LEGACY_NAMESPACE
        }
    ));
    database.cleanup().await;
}

/// A rerun after an interruption between the rename and the copy: rows already under the target
/// namespace are taken as renamed, the rest are renamed, and everything is copied once.
async fn adoption_resumes_after_the_rename(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let db = &database.db;
    legacy_only(
        db,
        &[
            (
                "com.astercosm.forge.test:cleanup",
                "com.astercosm.forge.test",
                "cleanup",
            ),
            (
                "aster_forge:audit-cleanup",
                LEGACY_NAMESPACE,
                "audit-cleanup",
            ),
        ],
    )
    .await;
    let outcome = legacy::import(RENAMES)
        .run(&SchemaManager::new(db))
        .await
        .expect("import");
    assert_eq!(
        outcome,
        LegacyImportOutcome::Imported {
            inserted: 2,
            already_present: 0
        }
    );
    assert!(!has_table(db, "scheduled_tasks").await);
    for id in [
        "com.astercosm.forge.test:cleanup",
        "com.astercosm.forge.test:audit-cleanup",
    ] {
        assert_eq!(
            column(db, id, "namespace").await.as_deref(),
            Some("com.astercosm.forge.test"),
            "{id}"
        );
    }
    database.cleanup().await;
}

// --- The insert (#211) --------------------------------------------------------------------------

/// A store over `db`, verified by the preflight a runtime-only consumer runs.
async fn preflight_store(db: &DatabaseConnection) -> Tasks {
    Tasks::connect(
        &SchemaPreflight::new(db)
            .require::<ScheduledTaskDbStore>()
            .run()
            .await
            .expect("preflight"),
    )
}

/// The catalog row of [`KEY`], read the way `ActiveModel::insert` read it back after its insert.
async fn read_task_row(db: &DatabaseConnection) -> Result<Option<sea_orm::QueryResult>, DbErr> {
    db.query_one_raw(Statement::from_sql_and_values(
        db.get_database_backend(),
        match db.get_database_backend() {
            DatabaseBackend::Postgres => {
                "SELECT display_name, next_run_at FROM aster_forge_scheduled_tasks \
                 WHERE task_id = $1"
            }
            _ => {
                "SELECT display_name, next_run_at FROM aster_forge_scheduled_tasks \
                 WHERE task_id = ?"
            }
        },
        [KEY.id().into()],
    ))
    .await
}

/// Records the kind of every query a connection runs.
#[derive(Default)]
struct QueryLog(std::sync::Mutex<Vec<aster_forge_db::DbQueryKind>>);

impl QueryLog {
    fn take(&self) -> Vec<aster_forge_db::DbQueryKind> {
        std::mem::take(&mut *self.0.lock().expect("query log"))
    }
}

impl aster_forge_db::DbMetricsRecorder for QueryLog {
    fn enabled(&self) -> bool {
        true
    }

    fn record_db_query(&self, metric: &aster_forge_db::DbQueryMetric) {
        self.0.lock().expect("query log").push(metric.kind);
    }
}

/// The first ensure of a task is exactly one `INSERT` on the store's connection: nothing is read
/// after it (#211), where `ActiveModel::insert` read the row back on `MySQL`. The pause-point test
/// below shows that a statement after the insert could fail while the row is already stored; this
/// shows none is issued. Ensuring an existing task is the insert, then one read, and an update
/// only when the display name changed; nothing reads the row back after that update either.
async fn the_first_ensure_is_exactly_one_insert(backend: Backend) {
    use aster_forge_db::DbQueryKind;

    let database = TestDatabase::new(backend).await;
    migrate_tasks(&database.db).await.expect("migrate");
    let log = std::sync::Arc::new(QueryLog::default());
    let handles = database.recorded_connection(log.clone()).await;
    let store = preflight_store(handles.writer()).await;
    log.take();
    store
        .at(at(0, 0))
        .ensure_scheduled_task(entry())
        .await
        .expect("ensure");
    assert_eq!(log.take(), [DbQueryKind::Insert], "the first ensure");
    store
        .at(at(60, 0))
        .ensure_scheduled_task(entry())
        .await
        .expect("ensure again");
    assert_eq!(
        log.take(),
        [DbQueryKind::Insert, DbQueryKind::Select],
        "an unchanged task"
    );
    store
        .at(at(60, 0))
        .ensure_scheduled_task(ScheduledTaskCatalogEntry {
            display_name: "Cleanup v2",
            ..entry()
        })
        .await
        .expect("refresh");
    assert_eq!(
        log.take(),
        [
            DbQueryKind::Insert,
            DbQueryKind::Select,
            DbQueryKind::Update
        ],
        "a renamed task"
    );
    assert_eq!(
        column(handles.writer(), &KEY.id(), "display_name")
            .await
            .as_deref(),
        Some("Cleanup v2")
    );
    handles.close().await.expect("close");
    database.cleanup().await;
}

/// The session setting that ends lock waits quickly.
fn short_lock_waits(backend: Backend) -> &'static str {
    match backend {
        Backend::Sqlite => "PRAGMA busy_timeout = 50",
        #[cfg(feature = "database-container-tests")]
        Backend::Postgres => "SET lock_timeout = '50ms'",
        #[cfg(feature = "database-container-tests")]
        Backend::MySql => "SET SESSION lock_wait_timeout = 1",
    }
}

/// Statements that lock every reader out of the catalog table on one connection, and the one
/// that lets them back in.
fn reader_lock(backend: Backend) -> (&'static [&'static str], &'static str) {
    match backend {
        // In the default rollback journal an exclusive lock keeps every reader out.
        Backend::Sqlite => (&["BEGIN EXCLUSIVE"], "ROLLBACK"),
        #[cfg(feature = "database-container-tests")]
        Backend::Postgres => (
            &[
                "BEGIN",
                "LOCK TABLE aster_forge_scheduled_tasks IN ACCESS EXCLUSIVE MODE",
            ],
            "ROLLBACK",
        ),
        #[cfg(feature = "database-container-tests")]
        Backend::MySql => (
            &["LOCK TABLES aster_forge_scheduled_tasks WRITE"],
            "UNLOCK TABLES",
        ),
    }
}

/// A failure after the insert cannot fail the ensure (#211). The ensure is paused right after its
/// insert (`scheduled_task_ensure.after_insert`) while another connection locks every reader out
/// of the table: from then on any statement on the store's connection fails with a retryable lock
/// timeout, the failure `ActiveModel::insert`'s read-back (on `MySQL`) reported as a failed ensure
/// although the row was stored. The ensure still succeeds, exactly one row exists, and it holds
/// what the ensure was given.
async fn a_failure_after_the_insert_cannot_fail_the_ensure(backend: Backend) {
    use aster_forge_db::interleave::Scenario;
    use aster_forge_db::{DatabaseErrorKind, DbError};

    let database = TestDatabase::new(backend).await;
    migrate_tasks(&database.db).await.expect("migrate");
    // The store gets one connection whose lock waits end quickly, the locker another.
    let store_db = database.second_connection().await;
    store_db
        .execute_unprepared(short_lock_waits(backend))
        .await
        .expect("short lock waits");
    let store = preflight_store(&store_db).await;
    let locker = database.second_connection().await;

    let scenario = Scenario::new();
    let after_insert = scenario
        .arm("scheduled_task_ensure.after_insert")
        .expect("arm");
    let writer = store.clone();
    let ensure = scenario.spawn("ensure", async move {
        writer.at(at(0, 0)).ensure_scheduled_task(entry()).await
    });
    let paused = after_insert
        .reached()
        .await
        .expect("paused after the insert");
    let (lock, unlock) = reader_lock(backend);
    for statement in lock {
        locker
            .execute_unprepared(statement)
            .await
            .expect("lock readers out");
    }
    paused.release();
    let ensured = ensure.join().await.expect("ensure task");

    // The lock is real for the read-back path: the read `ActiveModel::insert` issued after its
    // insert now fails on the store's connection with a retryable lock timeout.
    let read_back = read_task_row(&store_db)
        .await
        .expect_err("readers are locked out");
    assert_eq!(
        DbError::from(read_back).database_error_kind(),
        Some(DatabaseErrorKind::LockTimeout)
    );
    // An ensure fails with the same error.
    let blocked = store
        .at(at(0, 0))
        .ensure_scheduled_task(entry())
        .await
        .expect_err("readers are locked out");
    let ScheduledTaskStoreError::Database(blocked) = blocked else {
        panic!("expected a database error, got {blocked:?}");
    };
    assert_eq!(
        blocked.database_error_kind(),
        Some(DatabaseErrorKind::LockTimeout)
    );
    assert!(blocked.is_retryable());
    locker.execute_unprepared(unlock).await.expect("unlock");

    ensured.unwrap_or_else(|error| {
        panic!("the catalogued task was reported as failed: {error:?}");
    });
    assert_eq!(count_rows(&database.db, TABLE).await, 1, "exactly one row");
    let row = read_task_row(&database.db)
        .await
        .expect("the read works again")
        .expect("the inserted row is there");
    assert_eq!(
        row.try_get::<String>("", "display_name")
            .expect("display_name"),
        "Cleanup"
    );
    assert_eq!(
        row.try_get::<DateTime<Utc>>("", "next_run_at")
            .expect("next_run_at"),
        at(0, 0),
        "the row the ensure was given"
    );
    locker.close().await.expect("close");
    store_db.close().await.expect("close");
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
    catalog_limits_and_distinct_keys(backend).await;
    the_first_ensure_is_exactly_one_insert(backend).await;
    a_failure_after_the_insert_cannot_fail_the_ensure(backend).await;
    adoption_on_a_fresh_install(backend).await;
    adoption_keeps_the_next_run(backend).await;
    adoption_refuses_unplaceable_rows(backend).await;
    adoption_refuses_bad_renames(backend).await;
    adoption_resumes_after_the_rename(backend).await;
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
