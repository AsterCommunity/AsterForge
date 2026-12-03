//! The runtime lease table through its public API, on every backend (`SQLite` always;
//! `PostgreSQL` and `MySQL` with `database-container-tests`). Tables are created only by this
//! crate's migrations, through `run_product_migrations`.
//!
//! - **Startup contract**: the runtime set yields a `ForgeReady` the store connects from; without
//!   it, or with a column missing, startup fails naming exactly the gap; extending the domain
//!   twice is refused before any database access; history entries the build does not know are
//!   refused as unknown; the schema check follows the `PostgreSQL` search path.
//! - **Facade**: acquire, the fence check after a takeover, release; and on `PostgreSQL` and
//!   `MySQL` the driver-dependent races: generations and stale writes, one winner per takeover,
//!   same-owner reacquisition, takeover against renewal, and a takeover waiting for an open
//!   guarded transaction (`SQLite` serializes writers; its semantics are the unit tests').
//! - **Adoption**: the legacy `runtime_leases` table discarded or imported by `legacy::import()`.

mod common;

use aster_forge_db::schema::{
    ForgeStore, SchemaCheckError, SchemaGap, SchemaPreflight, SchemaPreflightError,
};
use aster_forge_db::transaction::with_transaction;
use aster_forge_db::{DatabaseErrorKind, DbError};
use aster_forge_db_migration::legacy::LegacyImportOutcome;
use aster_forge_db_migration::{
    FORGE_MIGRATION_TABLE, ForgeMigrations, ForgeMigrationsAssemblyError, ForgeMigrationsError,
    run_product_migrations,
};
use aster_forge_runtime::{
    DOMAIN, RuntimeLeaseAcquire, RuntimeLeaseClaim, RuntimeLeaseDbStore, RuntimeLeaseFence,
    RuntimeLeaseFenceError, RuntimeLeaseOwner, RuntimeLeaseStore, RuntimeLeaseStoreError,
    check_runtime_lease_fence, legacy, migrations,
};
use chrono::{DateTime, Utc};
use common::{Backend, NoProduct, TestDatabase, lock, migrate_runtime};
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};
use sea_orm_migration::prelude::*;

const TABLE: &str = "aster_forge_runtime_leases";
const LEASE: &str = "forge.lease.test";

fn fence(owner_id: &str, generation: i64) -> RuntimeLeaseFence {
    RuntimeLeaseFence {
        lease_id: LEASE.to_string(),
        owner_id: owner_id.to_string(),
        generation,
    }
}

async fn acquire(
    store: &RuntimeLeaseDbStore,
    owner_id: &str,
    now: DateTime<Utc>,
    ttl_secs: i64,
) -> RuntimeLeaseAcquire {
    store
        .try_acquire(RuntimeLeaseClaim {
            lease_id: LEASE,
            owner_id,
            now,
            expires_at: now + chrono::Duration::seconds(ttl_secs),
        })
        .await
        .expect("acquire should query")
}

async fn guarded_write(
    db: &DatabaseConnection,
    fence: &RuntimeLeaseFence,
    id: i64,
) -> Result<(), RuntimeLeaseFenceError> {
    with_transaction(db, async |txn| {
        check_runtime_lease_fence(txn, fence).await?;
        txn.execute_unprepared(&format!("INSERT INTO guarded_writes (id) VALUES ({id})"))
            .await
            .map_err(DbError::from)?;
        Ok::<_, RuntimeLeaseFenceError>(())
    })
    .await
}

async fn guarded_rows(db: &DatabaseConnection) -> Vec<i64> {
    db.query_all_raw(Statement::from_string(
        db.get_database_backend(),
        "SELECT id FROM guarded_writes ORDER BY id",
    ))
    .await
    .expect("guarded rows")
    .iter()
    .map(|row| row.try_get_by_index::<i64>(0).expect("id"))
    .collect()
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

/// The runtime set plus a product table for guarded writes.
async fn migrated(database: &TestDatabase) -> RuntimeLeaseDbStore {
    let store =
        RuntimeLeaseDbStore::connect(&migrate_runtime(&database.db).await.expect("migrate"))
            .expect("store");
    database
        .db
        .execute_unprepared("CREATE TABLE guarded_writes (id BIGINT PRIMARY KEY)")
        .await
        .expect("guarded writes table");
    store
}

// --- Startup contract -------------------------------------------------------------------------

/// An empty database plus the runtime set gives a `ForgeReady` the store connects from, and the
/// store works; a runtime that runs no migrations gets the same proof from the preflight.
async fn the_runtime_set_makes_the_store_ready(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let ready = migrate_runtime(&database.db).await.expect("migrate");
    assert_eq!(
        ready
            .tables()
            .iter()
            .map(aster_forge_db::TableSpec::table)
            .collect::<Vec<_>>(),
        [TABLE]
    );
    let store = RuntimeLeaseDbStore::connect(&ready).expect("store");
    assert_eq!(
        acquire(&store, "node-a", Utc::now(), 30).await,
        RuntimeLeaseAcquire::Acquired { generation: 1 }
    );
    let preflight = SchemaPreflight::new(&database.db)
        .require::<RuntimeLeaseDbStore>()
        .run()
        .await
        .expect("preflight");
    RuntimeLeaseDbStore::connect(&preflight).expect("store from the preflight");
    database.cleanup().await;
}

/// Without the runtime set, the store refuses to connect and names exactly the missing table and
/// the domain to extend; the preflight reports the same table missing on the database.
async fn without_the_runtime_set_the_table_is_missing(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let ready = run_product_migrations::<NoProduct>(&database.db, ForgeMigrations::new(), &lock())
        .await
        .expect("no domain");
    let error = RuntimeLeaseDbStore::connect(&ready).expect_err("runtime not extended");
    assert_eq!(error.domain(), &DOMAIN);
    assert_eq!(error.unverified(), [SchemaGap::Table(TABLE)]);
    assert!(
        error.store().ends_with("RuntimeLeaseDbStore"),
        "{}",
        error.store()
    );
    assert!(
        error
            .to_string()
            .contains("extend `com.astercosm.forge.runtime`'s migrations"),
        "{error}"
    );
    let error = SchemaPreflight::new(&database.db)
        .require::<RuntimeLeaseDbStore>()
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
    migrate_runtime(&database.db).await.expect("migrate");
    database
        .db
        .execute_unprepared(&format!("ALTER TABLE {TABLE} DROP COLUMN generation"))
        .await
        .expect("drop column");
    let error = migrate_runtime(&database.db)
        .await
        .expect_err("column gone");
    let ForgeMigrationsError::Schema(SchemaCheckError::SchemaOutdated(outdated)) = &error else {
        panic!("expected a schema gap, got {error:?}");
    };
    assert_eq!(
        outdated.gaps(),
        [SchemaGap::Columns {
            table: TABLE,
            columns: vec!["generation"],
        }]
    );
    database.cleanup().await;
}

/// Extending the runtime domain twice is an assembly error before any database access.
async fn extending_runtime_twice_is_refused(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let error = run_product_migrations::<NoProduct>(
        &database.db,
        ForgeMigrations::new()
            .extend(migrations())
            .extend(migrations()),
        &lock(),
    )
    .await
    .expect_err("runtime twice");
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

/// History entries this build does not know stop startup before any change: the runtime entries
/// when the domain is no longer extended, and a runtime entry from a newer build.
async fn unknown_runtime_history_is_refused(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    migrate_runtime(&database.db).await.expect("migrate");
    let error = run_product_migrations::<NoProduct>(&database.db, ForgeMigrations::new(), &lock())
        .await
        .expect_err("runtime dropped from the build");
    let ForgeMigrationsError::UnknownHistory(unknown) = &error else {
        panic!("expected unknown history, got {error:?}");
    };
    assert_eq!(
        unknown.unknown,
        ["com.astercosm.forge.runtime/m20261204_000001_runtime_leases"]
    );
    let future = "com.astercosm.forge.runtime/m20991231_000001_future";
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
    let error = migrate_runtime(&database.db)
        .await
        .expect_err("entry from a newer build");
    let ForgeMigrationsError::UnknownHistory(unknown) = &error else {
        panic!("expected unknown history, got {error:?}");
    };
    assert_eq!(unknown.unknown, [future]);
    database.cleanup().await;
}

// --- Facade -----------------------------------------------------------------------------------

/// Acquire, a guarded write, a takeover after expiry that rejects the stale leader's fence, then
/// release: the new leader keeps writing until it releases, and the next owner gets the next
/// generation.
async fn acquire_fence_takeover_release(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = migrated(&database).await;
    let db = &database.db;
    let now = Utc::now();
    assert_eq!(
        acquire(&store, "node-a", now, 1).await,
        RuntimeLeaseAcquire::Acquired { generation: 1 }
    );
    guarded_write(db, &fence("node-a", 1), 1)
        .await
        .expect("the leader writes");
    let later = now + chrono::Duration::seconds(5);
    assert_eq!(
        acquire(&store, "node-b", later, 30).await,
        RuntimeLeaseAcquire::Acquired { generation: 2 }
    );
    assert!(matches!(
        guarded_write(db, &fence("node-a", 1), 2)
            .await
            .expect_err("superseded"),
        RuntimeLeaseFenceError::Superseded {
            held: 1,
            current: Some(2)
        }
    ));
    guarded_write(db, &fence("node-b", 2), 3)
        .await
        .expect("the new leader writes");
    store
        .release(&fence("node-b", 2), later)
        .await
        .expect("release");
    assert_eq!(
        acquire(&store, "node-c", later, 30).await,
        RuntimeLeaseAcquire::Acquired { generation: 3 }
    );
    assert_eq!(guarded_rows(db).await, vec![1, 3], "write 2 rolled back");
    database.cleanup().await;
}

// --- Stored values and the insert (#211) ----------------------------------------------------------

fn utc(text: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(text)
        .expect("timestamp")
        .to_utc()
}

/// A store over `db`, verified by the preflight a runtime-only consumer runs.
async fn store_on(db: &DatabaseConnection) -> RuntimeLeaseDbStore {
    RuntimeLeaseDbStore::connect(
        &SchemaPreflight::new(db)
            .require::<RuntimeLeaseDbStore>()
            .run()
            .await
            .expect("preflight"),
    )
    .expect("store")
}

/// The lease row as stored: owner, generation and the four timestamps.
#[derive(Debug, PartialEq, Eq)]
struct StoredLease {
    owner_id: String,
    generation: i64,
    expires_at: DateTime<Utc>,
    last_renewed_at: DateTime<Utc>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

/// The lease row, read the way `ActiveModel::insert` read it back after its insert.
async fn read_lease_row(db: &DatabaseConnection) -> Result<Option<sea_orm::QueryResult>, DbErr> {
    db.query_one_raw(Statement::from_sql_and_values(
        db.get_database_backend(),
        match db.get_database_backend() {
            DatabaseBackend::Postgres => {
                "SELECT owner_id, generation, expires_at, last_renewed_at, created_at, \
                 updated_at FROM aster_forge_runtime_leases WHERE lease_id = $1"
            }
            _ => {
                "SELECT owner_id, generation, expires_at, last_renewed_at, created_at, \
                 updated_at FROM aster_forge_runtime_leases WHERE lease_id = ?"
            }
        },
        [LEASE.into()],
    ))
    .await
}

async fn stored_lease(db: &DatabaseConnection) -> StoredLease {
    let row = read_lease_row(db)
        .await
        .expect("read the lease row")
        .expect("the lease row");
    StoredLease {
        owner_id: row.try_get("", "owner_id").expect("owner_id"),
        generation: row.try_get("", "generation").expect("generation"),
        expires_at: row.try_get("", "expires_at").expect("expires_at"),
        last_renewed_at: row.try_get("", "last_renewed_at").expect("last_renewed_at"),
        created_at: row.try_get("", "created_at").expect("created_at"),
        updated_at: row.try_get("", "updated_at").expect("updated_at"),
    }
}

/// Every timestamp the store writes is truncated to microseconds the same way on every backend,
/// including just before 2000 (where `PostgreSQL`'s wire format counts from; its driver used to
/// round sub-microsecond times there up): a fresh
/// read on a connection the writes never used equals what each operation was given, truncated,
/// after the first acquisition, a renewal, a release and a takeover, each a microsecond apart so
/// that every written field moves and every kept one is seen to stay. A contender's standby
/// reports the stored expiry. The contender has a pool of its own; `reader` only reads.
async fn stored_timestamps_equal_a_fresh_read(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = migrated(&database).await;
    let reader = database.second_connection().await;
    let contender_db = database.second_connection().await;
    let contender = store_on(&contender_db).await;
    let cases = [
        (
            utc("2026-06-01T12:00:00.123456789Z"),
            utc("2026-06-01T12:00:00.123456Z"),
        ),
        (
            utc("1999-12-31T23:59:59.999999999Z"),
            utc("1999-12-31T23:59:59.999999Z"),
        ),
    ];
    for (given, stored) in cases {
        database
            .db
            .execute_unprepared("DELETE FROM aster_forge_runtime_leases")
            .await
            .expect("clear leases");
        let ttl = chrono::Duration::seconds(30);

        // The first acquisition: one insert.
        assert_eq!(
            acquire(&store, "node-a", given, 30).await,
            RuntimeLeaseAcquire::Acquired { generation: 1 },
            "{given}"
        );
        assert_eq!(
            stored_lease(&reader).await,
            StoredLease {
                owner_id: "node-a".to_owned(),
                generation: 1,
                expires_at: stored + ttl,
                last_renewed_at: stored,
                created_at: stored,
                updated_at: stored,
            },
            "acquired at {given}"
        );
        // A contender sees the holder's stored expiry, through the store.
        assert_eq!(
            acquire(&contender, "node-b", given, 30).await,
            RuntimeLeaseAcquire::Standby {
                owner: Some(RuntimeLeaseOwner {
                    owner_id: "node-a".to_owned(),
                    expires_at: stored + ttl,
                }),
            },
            "standby at {given}"
        );

        assert_later_steps(&store, &contender, &reader, given, stored).await;
    }
    contender_db.close().await.expect("close");
    reader.close().await.expect("close");
    database.cleanup().await;
}

/// Renew, release and takeover of the lease acquired at `given` (stored as `stored`), each a
/// microsecond after the previous step.
async fn assert_later_steps(
    store: &RuntimeLeaseDbStore,
    contender: &RuntimeLeaseDbStore,
    reader: &DatabaseConnection,
    given: DateTime<Utc>,
    stored: DateTime<Utc>,
) {
    let ttl = chrono::Duration::seconds(30);
    // Each later step one microsecond on (and still sub-microsecond): every field it
    // writes moves, every field it keeps stays.
    let step = |micros: i64| given + chrono::Duration::microseconds(micros);
    let stored_step = |micros: i64| stored + chrono::Duration::microseconds(micros);

    // A renewal moves expiry, last renewal and update, never creation or generation.
    assert!(
        store
            .renew(&fence("node-a", 1), step(1), step(1) + ttl)
            .await
            .expect("renew")
    );
    assert_eq!(
        stored_lease(reader).await,
        StoredLease {
            owner_id: "node-a".to_owned(),
            generation: 1,
            expires_at: stored_step(1) + ttl,
            last_renewed_at: stored_step(1),
            created_at: stored,
            updated_at: stored_step(1),
        },
        "renewed at {given}"
    );

    // A release expires the row at the epoch and moves only the update.
    store
        .release(&fence("node-a", 1), step(2))
        .await
        .expect("release");
    assert_eq!(
        stored_lease(reader).await,
        StoredLease {
            owner_id: "node-a".to_owned(),
            generation: 1,
            expires_at: DateTime::UNIX_EPOCH,
            last_renewed_at: stored_step(1),
            created_at: stored,
            updated_at: stored_step(2),
        },
        "released at {given}"
    );

    // A takeover by the contender writes its own values under the next generation and keeps
    // the creation time.
    assert_eq!(
        acquire(contender, "node-b", step(3), 60).await,
        RuntimeLeaseAcquire::Acquired { generation: 2 }
    );
    assert_eq!(
        stored_lease(reader).await,
        StoredLease {
            owner_id: "node-b".to_owned(),
            generation: 2,
            expires_at: stored_step(3) + chrono::Duration::seconds(60),
            last_renewed_at: stored_step(3),
            created_at: stored,
            updated_at: stored_step(3),
        },
        "taken over at {given}"
    );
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

/// Statements that lock every reader out of the lease table on one connection, and the one that
/// lets them back in.
fn reader_lock(backend: Backend) -> (&'static [&'static str], &'static str) {
    match backend {
        // In the default rollback journal an exclusive lock keeps every reader out.
        Backend::Sqlite => (&["BEGIN EXCLUSIVE"], "ROLLBACK"),
        #[cfg(feature = "database-container-tests")]
        Backend::Postgres => (
            &[
                "BEGIN",
                "LOCK TABLE aster_forge_runtime_leases IN ACCESS EXCLUSIVE MODE",
            ],
            "ROLLBACK",
        ),
        #[cfg(feature = "database-container-tests")]
        Backend::MySql => (
            &["LOCK TABLES aster_forge_runtime_leases WRITE"],
            "UNLOCK TABLES",
        ),
    }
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

/// The first acquisition of a lease is exactly one `INSERT` on the store's connection: no read
/// before it and none after it (#211). Any statement after the insert could fail while the lease
/// is already held; the lock probe below shows such a failure is reported, this shows none is
/// issued, wherever it would sit relative to the test hook.
async fn the_first_acquisition_is_exactly_one_insert(backend: Backend) {
    use aster_forge_db::DbQueryKind;

    let database = TestDatabase::new(backend).await;
    migrate_runtime(&database.db).await.expect("migrate");
    let log = std::sync::Arc::new(QueryLog::default());
    let handles = database.recorded_connection(log.clone()).await;
    let store = store_on(handles.writer()).await;
    log.take();
    assert_eq!(
        acquire(&store, "node-a", Utc::now(), 30).await,
        RuntimeLeaseAcquire::Acquired { generation: 1 }
    );
    assert_eq!(log.take(), [DbQueryKind::Insert], "the first acquisition");
    // A takeover is not a first acquisition: it reads the row, then updates it.
    let later = Utc::now() + chrono::Duration::minutes(5);
    assert_eq!(
        acquire(&store, "node-b", later, 30).await,
        RuntimeLeaseAcquire::Acquired { generation: 2 }
    );
    let takeover = log.take();
    assert_eq!(takeover.first(), Some(&DbQueryKind::Insert), "{takeover:?}");
    assert!(takeover.contains(&DbQueryKind::Update), "{takeover:?}");
    handles.close().await.expect("close");
    database.cleanup().await;
}

/// A failure after the insert cannot fail the first acquisition or skip a generation (#211).
/// The acquisition is paused right after its insert (`runtime_lease_acquire.after_insert`) while
/// another connection locks every reader out of the table: from then on, any statement on the
/// store's connection fails with a retryable lock timeout, the failure that
/// `ActiveModel::insert`'s read-back (on `MySQL`) turned into a takeover of the claimant's own
/// row under generation 2, or into an error while holding the lease. The acquisition still
/// returns generation 1, exactly one row exists, and it holds generation 1 for that owner.
async fn a_failure_after_the_insert_cannot_fail_the_acquisition(backend: Backend) {
    use aster_forge_db::interleave::Scenario;

    let database = TestDatabase::new(backend).await;
    migrate_runtime(&database.db).await.expect("migrate");
    // The store gets one connection whose lock waits end quickly, the locker another.
    let store_db = database.second_connection().await;
    store_db
        .execute_unprepared(short_lock_waits(backend))
        .await
        .expect("short lock waits");
    let store = store_on(&store_db).await;
    let locker = database.second_connection().await;

    let scenario = Scenario::new();
    let after_insert = scenario
        .arm("runtime_lease_acquire.after_insert")
        .expect("arm");
    let claimant = store.clone();
    let now = Utc::now();
    let acquisition = scenario.spawn("acquire", async move {
        claimant
            .try_acquire(RuntimeLeaseClaim {
                lease_id: LEASE,
                owner_id: "node-a",
                now,
                expires_at: now + chrono::Duration::seconds(30),
            })
            .await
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
    let acquired = acquisition.join().await.expect("acquire task");

    // The lock is real for the read-back path: the read `ActiveModel::insert` issued after its
    // insert now fails on the store's connection with a retryable lock timeout.
    let read_back = read_lease_row(&store_db)
        .await
        .expect_err("readers are locked out");
    assert_eq!(
        DbError::from(read_back).database_error_kind(),
        Some(DatabaseErrorKind::LockTimeout)
    );
    // An acquisition fails with the same error. It is not a duplicate key, so it is returned as
    // it is.
    let blocked = store
        .try_acquire(RuntimeLeaseClaim {
            lease_id: "forge.lease.other",
            owner_id: "node-b",
            now,
            expires_at: now + chrono::Duration::seconds(30),
        })
        .await
        .expect_err("readers are locked out");
    let RuntimeLeaseStoreError::Database(blocked) = blocked else {
        panic!("expected a database error, got {blocked:?}");
    };
    assert_eq!(
        blocked.database_error_kind(),
        Some(DatabaseErrorKind::LockTimeout)
    );
    assert!(blocked.is_retryable());
    locker.execute_unprepared(unlock).await.expect("unlock");
    assert!(
        read_lease_row(&store_db)
            .await
            .expect("the read works again")
            .is_some(),
        "the inserted row is there"
    );

    let acquired = acquired.unwrap_or_else(|error| {
        panic!("the held lease was reported as failed: {error:?}");
    });
    assert_eq!(acquired, RuntimeLeaseAcquire::Acquired { generation: 1 });
    assert_eq!(count_rows(&database.db, TABLE).await, 1, "exactly one row");
    let row = stored_lease(&database.db).await;
    assert_eq!(
        (row.owner_id.as_str(), row.generation),
        ("node-a", 1),
        "the returned fence is the stored one"
    );
    assert_fence_current(&database.db, &fence("node-a", 1)).await;
    locker.close().await.expect("close");
    store_db.close().await.expect("close");
    database.cleanup().await;
}

/// Owner ids compare byte for byte on every backend. A claimant `NODE-A` reads `node-a`'s
/// expired lease and pauses before its compare-and-set (`runtime_lease_acquire.after_read`);
/// `node-a` renews meanwhile. The takeover then matches neither the owner (another id) nor
/// expiry, so it does not happen: under a case-insensitive `owner_id` (`MySQL`'s default
/// collation) it took the renewed lease over. `NODE-A`'s fence never renews or releases
/// `node-a`'s lease either.
async fn owner_ids_differing_in_case_are_different_owners(backend: Backend) {
    use aster_forge_db::interleave::Scenario;

    let database = TestDatabase::new(backend).await;
    let store = migrated(&database).await;
    let start = utc("2026-06-01T12:00:00Z");
    assert_eq!(
        acquire(&store, "node-a", start, 1).await,
        RuntimeLeaseAcquire::Acquired { generation: 1 }
    );
    let later = start + chrono::Duration::seconds(5);

    let scenario = Scenario::new();
    let after_read = scenario
        .arm("runtime_lease_acquire.after_read")
        .expect("arm");
    let claimant = store.clone();
    let takeover = scenario.spawn("takeover", async move {
        acquire(&claimant, "NODE-A", later, 30).await
    });
    let paused = after_read.reached().await.expect("paused after the read");
    assert!(
        store
            .renew(
                &fence("node-a", 1),
                later,
                later + chrono::Duration::seconds(30)
            )
            .await
            .expect("renew"),
        "the holder renews its expired, untaken lease"
    );
    paused.release();
    assert_eq!(
        takeover.join().await.expect("takeover task"),
        RuntimeLeaseAcquire::Standby {
            owner: Some(RuntimeLeaseOwner {
                owner_id: "node-a".to_owned(),
                expires_at: later + chrono::Duration::seconds(30),
            }),
        },
        "a renewed lease is not taken over by an owner id differing only in case"
    );

    assert!(
        !store
            .renew(
                &fence("NODE-A", 1),
                later,
                later + chrono::Duration::seconds(60)
            )
            .await
            .expect("renew"),
        "another owner's fence does not renew"
    );
    store
        .release(&fence("NODE-A", 1), later)
        .await
        .expect("release");
    let row = stored_lease(&database.db).await;
    assert_eq!(
        (row.owner_id.as_str(), row.generation, row.expires_at),
        ("node-a", 1, later + chrono::Duration::seconds(30)),
        "another owner's fence does not release"
    );
    database.cleanup().await;
}

/// The returned fence passes the fence check in a fresh transaction.
async fn assert_fence_current(db: &DatabaseConnection, fence: &RuntimeLeaseFence) {
    with_transaction(db, async |txn| check_runtime_lease_fence(txn, fence).await)
        .await
        .expect("the returned fence is current");
}

// --- Driver races (`PostgreSQL` and `MySQL`) -----------------------------------------------------

#[cfg(feature = "database-container-tests")]
mod races {
    use super::*;
    use std::time::Duration;
    use tokio::sync::Notify;

    /// Upper bound for a coordinated two-connection scenario.
    const COORDINATION_TIMEOUT: Duration = Duration::from_secs(30);

    /// A store over the already migrated `db`: the preflight a runtime-only consumer runs.
    pub(super) async fn races_store(db: &DatabaseConnection) -> RuntimeLeaseDbStore {
        let ready = SchemaPreflight::new(db)
            .require::<RuntimeLeaseDbStore>()
            .run()
            .await
            .expect("preflight");
        RuntimeLeaseDbStore::connect(&ready).expect("store")
    }

    pub(super) async fn reset(db: &DatabaseConnection) {
        db.execute_unprepared("DELETE FROM aster_forge_runtime_leases")
            .await
            .expect("clear leases");
        db.execute_unprepared("DELETE FROM guarded_writes")
            .await
            .expect("clear writes");
    }

    /// Generations move on every acquisition and never on renewal or release; a
    /// stale leader's guarded write is rolled back and the new leader's succeeds.
    pub(super) async fn assert_generations_and_stale_writes(db: &DatabaseConnection) {
        reset(db).await;
        let store = races_store(db).await;
        let now = Utc::now();
        assert_eq!(
            acquire(&store, "node-a", now, 1).await,
            RuntimeLeaseAcquire::Acquired { generation: 1 }
        );
        let at = now + chrono::Duration::milliseconds(500);
        assert!(
            store
                .renew(&fence("node-a", 1), at, at + chrono::Duration::seconds(1))
                .await
                .expect("renew")
        );
        guarded_write(db, &fence("node-a", 1), 1)
            .await
            .expect("current leader writes");

        let later = now + chrono::Duration::seconds(5);
        assert_eq!(
            acquire(&store, "node-b", later, 30).await,
            RuntimeLeaseAcquire::Acquired { generation: 2 }
        );
        let stale = guarded_write(db, &fence("node-a", 1), 2)
            .await
            .expect_err("superseded fence");
        assert!(matches!(
            stale,
            RuntimeLeaseFenceError::Superseded {
                held: 1,
                current: Some(2)
            }
        ));
        assert!(
            !store
                .renew(&fence("node-a", 1), later, later)
                .await
                .expect("renew"),
            "a stale generation cannot renew"
        );
        guarded_write(db, &fence("node-b", 2), 3)
            .await
            .expect("new leader writes");

        // Clean handoff: release keeps the generation, a renewal that arrives
        // after the release cannot revive it, and the next owner gets 3 even
        // with a clock behind the releaser's.
        store
            .release(&fence("node-b", 2), later)
            .await
            .expect("release");
        assert!(
            !store
                .renew(
                    &fence("node-b", 2),
                    later,
                    later + chrono::Duration::seconds(30)
                )
                .await
                .expect("renew"),
            "a released lease is not renewable"
        );
        assert_eq!(
            acquire(&store, "node-c", later - chrono::Duration::seconds(10), 30).await,
            RuntimeLeaseAcquire::Acquired { generation: 3 }
        );
        guarded_write(db, &fence("node-c", 3), 4)
            .await
            .expect("no false rejection after a clean handoff");
        assert_eq!(guarded_rows(db).await, vec![1, 3, 4]);
    }

    /// Contenders racing one expired row: exactly one acquisition wins.
    pub(super) async fn assert_one_winner_per_takeover(db: &DatabaseConnection) {
        reset(db).await;
        let store = races_store(db).await;
        let now = Utc::now();
        acquire(&store, "node-old", now - chrono::Duration::seconds(60), 1).await;

        let contenders = (0..8).map(|index| {
            let store = store.clone();
            tokio::spawn(async move {
                let owner = format!("node-{index}");
                acquire(&store, &owner, Utc::now(), 30).await
            })
        });
        let results = futures::future::join_all(contenders).await;
        let winners: Vec<i64> = results
            .into_iter()
            .filter_map(|result| match result.expect("contender joins") {
                RuntimeLeaseAcquire::Acquired { generation } => Some(generation),
                RuntimeLeaseAcquire::Standby { .. } => None,
            })
            .collect();
        assert_eq!(winners, vec![2]);
    }

    /// Concurrent reacquisitions by the same owner: `owner_or_expired` holds for
    /// all of them, so only the generation compare-and-set separates them. A
    /// contender that reads after another one won legitimately reacquires with
    /// the next generation; what must never happen is two contenders getting
    /// the same generation.
    ///
    /// Probabilistic coverage: `tokio::spawn` does not force two contenders to read the same
    /// generation before either compare-and-set runs, so a missing generation predicate fails
    /// this test only when the scheduler happens to interleave them (ten rounds of eight raise
    /// the odds; they do not guarantee it). `PostgreSQL` has a deterministic version
    /// (`assert_same_owner_contenders_reading_one_generation_have_one_winner`); `MySQL` has
    /// none, since its duplicate-key check blocks under the holder's lock. Converting these races
    /// to pause-point interleavings is tracked in #240.
    pub(super) async fn assert_one_winner_for_same_owner_reacquire(db: &DatabaseConnection) {
        for _ in 0..10 {
            reset(db).await;
            let store = races_store(db).await;
            acquire(&store, "node-a", Utc::now(), 30).await;
            let now = Utc::now();
            let contenders = (0..8).map(|_| {
                let store = store.clone();
                tokio::spawn(async move { acquire(&store, "node-a", now, 30).await })
            });
            let winners: Vec<i64> = futures::future::join_all(contenders)
                .await
                .into_iter()
                .filter_map(|result| match result.expect("contender joins") {
                    RuntimeLeaseAcquire::Acquired { generation } => Some(generation),
                    RuntimeLeaseAcquire::Standby { .. } => None,
                })
                .collect();
            assert_generations_unique_and_stored(db, winners).await;
        }
    }

    /// Deterministic same-owner race on `PostgreSQL`: a holder locks the lease
    /// row, so both contenders read generation 1 (plain reads are not blocked)
    /// and then queue their compare-and-set `UPDATE` behind the lock. The probe
    /// confirms both are blocked by the holder's own connection before it
    /// commits. Exactly one may win; the other re-evaluates
    /// `generation = 1`, matches nothing and stays standby. The second waiter
    /// queues behind the first one's tuple lock, so the probe counts every
    /// blocked session in this test's private database rather than only those
    /// blocked directly by the holder.
    ///
    /// `MySQL` cannot be staged this way: its `INSERT` duplicate check takes a
    /// shared lock and blocks before the read, so the contenders would proceed
    /// in arbitrary order after the release.
    pub(super) async fn assert_same_owner_contenders_reading_one_generation_have_one_winner(
        db: &DatabaseConnection,
    ) {
        reset(db).await;
        let store = races_store(db).await;
        acquire(&store, "node-a", Utc::now(), 30).await;
        let locked = Notify::new();
        let release_holder = Notify::new();

        let holder = with_transaction(db, async |txn| {
            // The row lock a guarded transaction holds, taken through the public fence check.
            check_runtime_lease_fence(txn, &fence("node-a", 1))
                .await
                .map_err(|error| DbError::database_operation(error.to_string()))?;
            locked.notify_one();
            release_holder.notified().await;
            Ok::<_, DbError>(())
        });
        let contenders = async {
            locked.notified().await;
            let blocked_sql = "SELECT COUNT(*)::bigint FROM pg_stat_activity \
                               WHERE datname = current_database() \
                               AND cardinality(pg_blocking_pids(pid)) > 0";
            let now = Utc::now();
            let first = acquire(&store, "node-a", now, 30);
            let second = acquire(&store, "node-a", now, 30);
            let both = async { tokio::join!(first, second) };
            tokio::pin!(both);
            loop {
                let blocked = async {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    scalar(db, blocked_sql).await >= 2
                };
                tokio::select! {
                    result = &mut both => {
                        panic!("a contender finished while the row lock was held: {result:?}")
                    }
                    blocked = blocked => if blocked { break; }
                }
            }
            release_holder.notify_one();
            both.await
        };
        let (holder, (first, second)) = tokio::time::timeout(COORDINATION_TIMEOUT, async {
            tokio::join!(holder, contenders)
        })
        .await
        .expect("coordinated race should finish");
        holder.expect("holder commits");

        let winners: Vec<i64> = [first, second]
            .into_iter()
            .filter_map(|result| match result {
                RuntimeLeaseAcquire::Acquired { generation } => Some(generation),
                RuntimeLeaseAcquire::Standby { .. } => None,
            })
            .collect();
        assert_eq!(
            winners,
            vec![2],
            "both read generation 1; only one CAS may land"
        );
        assert_generations_unique_and_stored(db, winners).await;
    }

    /// Winners must hold distinct, consecutive generations starting at 2, and
    /// the stored generation must be the last one handed out.
    pub(super) async fn assert_generations_unique_and_stored(
        db: &DatabaseConnection,
        mut winners: Vec<i64>,
    ) {
        winners.sort_unstable();
        assert_eq!(winners.first(), Some(&2), "at least one contender wins");
        let expected: Vec<i64> = (2..).take(winners.len()).collect();
        assert_eq!(winners, expected, "no generation is handed out twice");
        let stored = db
            .query_one_raw(Statement::from_string(
                db.get_database_backend(),
                format!(
                    "SELECT generation FROM aster_forge_runtime_leases WHERE lease_id = '{LEASE}'"
                ),
            ))
            .await
            .expect("generation query")
            .expect("lease row")
            .try_get_by_index::<i64>(0)
            .expect("generation");
        assert_eq!(Some(&stored), winners.last());
    }

    /// A stale leader's renewal racing a takeover: exactly one of them wins, and
    /// the stored generation agrees with the winner.
    pub(super) async fn assert_takeover_and_renewal_exclude_each_other(db: &DatabaseConnection) {
        for _ in 0..20 {
            reset(db).await;
            let store = races_store(db).await;
            let now = Utc::now();
            acquire(&store, "node-a", now - chrono::Duration::seconds(60), 1).await;
            let leader_a = fence("node-a", 1);
            let renewal = {
                let store = store.clone();
                let leader_a = leader_a.clone();
                tokio::spawn(async move {
                    store
                        .renew(&leader_a, now, now + chrono::Duration::seconds(30))
                        .await
                        .expect("renew")
                })
            };
            let takeover = {
                let store = store.clone();
                tokio::spawn(async move { acquire(&store, "node-b", now, 30).await })
            };
            let renewed = renewal.await.expect("renewal joins");
            let takeover = takeover.await.expect("takeover joins");
            let expected_generation = match (renewed, takeover) {
                (true, RuntimeLeaseAcquire::Standby { .. }) => 1,
                (false, RuntimeLeaseAcquire::Acquired { generation: 2 }) => 2,
                other => panic!("renewal and takeover must exclude each other: {other:?}"),
            };
            let stored = db
                .query_one_raw(Statement::from_string(
                    db.get_database_backend(),
                    format!(
                        "SELECT generation FROM aster_forge_runtime_leases WHERE lease_id = '{LEASE}'"
                    ),
                ))
                .await
                .expect("generation query")
                .expect("lease row")
                .try_get_by_index::<i64>(0)
                .expect("generation");
            assert_eq!(stored, expected_generation);
        }
    }

    /// Backend queries that identify the guarded transaction's connection and
    /// count sessions blocked by exactly that connection.
    pub(super) struct LockWaitProbe {
        pub(super) holder_id_sql: &'static str,
        /// `{holder}` is replaced by the holder's connection id.
        pub(super) blocked_by_holder_sql: &'static str,
    }

    async fn scalar<C: ConnectionTrait>(db: &C, sql: &str) -> i64 {
        db.query_one_raw(Statement::from_string(db.get_database_backend(), sql))
            .await
            .expect("scalar query")
            .expect("scalar row")
            .try_get_by_index::<i64>(0)
            .expect("scalar value")
    }

    /// A takeover that starts while the old leader's guarded transaction is open
    /// waits for that transaction: the takeover is observed blocked by the
    /// holder's own connection, the guarded write commits first, then the
    /// takeover gets the next generation and the old fence is rejected.
    pub(super) async fn assert_takeover_waits_for_open_guarded_transaction(
        db: &DatabaseConnection,
        probe: &LockWaitProbe,
    ) {
        reset(db).await;
        let store = races_store(db).await;
        let now = Utc::now();
        acquire(&store, "node-a", now - chrono::Duration::seconds(60), 1).await;
        let leader_a = fence("node-a", 1);
        let holder_id = std::sync::Mutex::new(None);
        let locked = Notify::new();
        let release_holder = Notify::new();

        let holder = with_transaction(db, async |txn| {
            check_runtime_lease_fence(txn, &leader_a).await?;
            *holder_id.lock().expect("holder id") = Some(scalar(txn, probe.holder_id_sql).await);
            locked.notify_one();
            release_holder.notified().await;
            txn.execute_unprepared("INSERT INTO guarded_writes (id) VALUES (1)")
                .await
                .map_err(DbError::from)?;
            Ok::<_, RuntimeLeaseFenceError>(())
        });
        let contender = async {
            locked.notified().await;
            let holder = holder_id.lock().expect("holder id").expect("holder id set");
            let blocked_sql = probe
                .blocked_by_holder_sql
                .replace("{holder}", &holder.to_string());
            let takeover = acquire(&store, "node-b", Utc::now(), 30);
            tokio::pin!(takeover);
            loop {
                let blocked = async {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    scalar(db, &blocked_sql).await > 0
                };
                tokio::select! {
                    result = &mut takeover => {
                        panic!("the takeover finished while the guarded transaction was open: {result:?}")
                    }
                    blocked = blocked => if blocked { break; }
                }
            }
            release_holder.notify_one();
            takeover.await
        };
        let (holder, takeover) = tokio::time::timeout(COORDINATION_TIMEOUT, async {
            tokio::join!(holder, contender)
        })
        .await
        .expect("coordinated takeover should finish");

        holder.expect("the guarded write commits before the takeover");
        assert_eq!(takeover, RuntimeLeaseAcquire::Acquired { generation: 2 });
        assert_eq!(guarded_rows(db).await, vec![1]);
        assert!(
            guarded_write(db, &leader_a, 2)
                .await
                .expect_err("after the takeover the old fence is stale")
                .is_superseded()
        );
    }

    /// The schema check resolves the table through the connection's `search_path`, the same way the
    /// unqualified lease SQL does.
    pub(super) async fn assert_schema_check_follows_search_path(
        db: &DatabaseConnection,
        url: &str,
    ) {
        let set_search_path = |path: &str| {
            format!(
                "DO $$ BEGIN EXECUTE format('ALTER DATABASE %I SET search_path = {path}', \
                 current_database()); END $$"
            )
        };
        db.execute_unprepared("CREATE SCHEMA IF NOT EXISTS app")
            .await
            .expect("app schema");
        let preflight = |db: DatabaseConnection| async move {
            let result = SchemaPreflight::new(&db)
                .require::<RuntimeLeaseDbStore>()
                .run()
                .await
                .map(|_| ());
            db.close().await.expect("close");
            result
        };

        // current_schema() is `app`, but the table lives in `public`.
        db.execute_unprepared(&set_search_path("app, public"))
            .await
            .expect("search_path");
        preflight(sea_orm::Database::connect(url).await.expect("pool"))
            .await
            .expect("the table is found through the search_path");

        // Not on the search_path at all: the lease SQL could not see it either.
        db.execute_unprepared(&set_search_path("app"))
            .await
            .expect("search_path");
        let error = preflight(sea_orm::Database::connect(url).await.expect("pool"))
            .await
            .expect_err("table not resolvable");
        let SchemaPreflightError::Check(SchemaCheckError::SchemaOutdated(outdated)) = error else {
            panic!("expected a schema gap, got {error:?}");
        };
        assert_eq!(outdated.gaps(), [SchemaGap::Table(TABLE)]);
        db.execute_unprepared(
            "DO $$ BEGIN EXECUTE format('ALTER DATABASE %I RESET search_path', current_database()); \
             END $$",
        )
        .await
        .expect("reset search_path");
    }
}

#[cfg(feature = "database-container-tests")]
use races::*;

// --- Adoption of the legacy table -------------------------------------------------------------

/// A shipped product migration creating the legacy table (without `generation`).
struct LegacyRuntimeLeases;

impl MigrationName for LegacyRuntimeLeases {
    fn name(&self) -> &'static str {
        "m20260101_000001_runtime_leases"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for LegacyRuntimeLeases {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .create_table(legacy::create_runtime_leases_table(
                manager.get_database_backend(),
            ))
            .await
    }
}

/// The usual adoption migration: leases are short-lived, so the legacy table is discarded.
struct DiscardRuntimeLeases;

impl MigrationName for DiscardRuntimeLeases {
    fn name(&self) -> &'static str {
        "m20261204_000001_discard_runtime_leases"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for DiscardRuntimeLeases {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        legacy::import().discard(manager).await?;
        Ok(())
    }
}

struct PreAdoption;

impl MigratorTrait for PreAdoption {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![Box::new(LegacyRuntimeLeases)]
    }
}

struct Adopted;

impl MigratorTrait for Adopted {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![
            Box::new(LegacyRuntimeLeases),
            Box::new(DiscardRuntimeLeases),
        ]
    }
}

/// Seeds the legacy table with a lease `old-runtime` holds from `now` for 60 seconds.
async fn seed_legacy_lease(db: &DatabaseConnection, now: DateTime<Utc>) {
    let mut insert = Query::insert();
    insert
        .into_table(Alias::new("runtime_leases"))
        .columns(
            [
                "lease_id",
                "owner_id",
                "expires_at",
                "last_renewed_at",
                "created_at",
                "updated_at",
            ]
            .map(Alias::new),
        )
        .values_panic([
            LEASE.into(),
            "old-runtime".into(),
            (now + chrono::Duration::seconds(60)).into(),
            now.into(),
            now.into(),
            now.into(),
        ]);
    db.execute(&insert).await.expect("seed legacy lease");
}

/// Discarding drops the legacy table without copying: the next acquisition starts at generation
/// 1 even though the old owner's lease had not expired.
async fn adoption_discards_the_legacy_leases(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let db = &database.db;
    PreAdoption::up(db, None).await.expect("legacy schema");
    let now = utc("2026-06-01T12:00:00Z");
    seed_legacy_lease(db, now).await;
    let ready =
        run_product_migrations::<Adopted>(db, ForgeMigrations::new().extend(migrations()), &lock())
            .await
            .expect("adopt");
    assert!(!has_table(db, "runtime_leases").await);
    assert_eq!(count_rows(db, TABLE).await, 0);
    assert_eq!(
        legacy::import()
            .discard(&SchemaManager::new(db))
            .await
            .expect("discard again"),
        LegacyImportOutcome::NoLegacyTable,
        "a second discard finds nothing"
    );
    let store = RuntimeLeaseDbStore::connect(&ready).expect("store");
    assert_eq!(
        acquire(&store, "node-a", now, 30).await,
        RuntimeLeaseAcquire::Acquired { generation: 1 }
    );
    database.cleanup().await;
}

/// Importing instead copies the lease without a `generation` column (the target's default 0), so
/// the old owner stays the holder and the next takeover gets generation 1.
async fn adoption_can_import_a_lease_without_generation(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let db = &database.db;
    PreAdoption::up(db, None).await.expect("legacy schema");
    let now = utc("2026-06-01T12:00:00Z");
    seed_legacy_lease(db, now).await;
    // The Forge table, with the product's history still holding only the legacy migration.
    let ready = run_product_migrations::<PreAdoption>(
        db,
        ForgeMigrations::new().extend(migrations()),
        &lock(),
    )
    .await
    .expect("forge table");
    let manager = SchemaManager::new(db);
    assert_eq!(
        legacy::import().run(&manager).await.expect("import"),
        LegacyImportOutcome::Imported {
            inserted: 1,
            already_present: 0
        }
    );
    let store = RuntimeLeaseDbStore::connect(&ready).expect("store");
    assert!(matches!(
        acquire(&store, "node-a", now, 30).await,
        RuntimeLeaseAcquire::Standby { owner: Some(owner) } if owner.owner_id == "old-runtime"
    ));
    assert_eq!(
        acquire(&store, "node-a", now + chrono::Duration::seconds(61), 30).await,
        RuntimeLeaseAcquire::Acquired { generation: 1 }
    );
    database.cleanup().await;
}

// --- Backends -----------------------------------------------------------------------------------

async fn contract(backend: Backend) {
    the_runtime_set_makes_the_store_ready(backend).await;
    without_the_runtime_set_the_table_is_missing(backend).await;
    a_dropped_column_fails_startup_with_that_column(backend).await;
    extending_runtime_twice_is_refused(backend).await;
    unknown_runtime_history_is_refused(backend).await;
    acquire_fence_takeover_release(backend).await;
    stored_timestamps_equal_a_fresh_read(backend).await;
    a_failure_after_the_insert_cannot_fail_the_acquisition(backend).await;
    the_first_acquisition_is_exactly_one_insert(backend).await;
    owner_ids_differing_in_case_are_different_owners(backend).await;
    adoption_discards_the_legacy_leases(backend).await;
    adoption_can_import_a_lease_without_generation(backend).await;
}

#[tokio::test]
async fn sqlite_runtime_lease_table() {
    contract(Backend::Sqlite).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn postgres_runtime_lease_table() {
    contract(Backend::Postgres).await;
    let database = TestDatabase::new(Backend::Postgres).await;
    migrated(&database).await;
    let db = &database.db;
    assert_generations_and_stale_writes(db).await;
    assert_one_winner_per_takeover(db).await;
    assert_one_winner_for_same_owner_reacquire(db).await;
    assert_same_owner_contenders_reading_one_generation_have_one_winner(db).await;
    assert_takeover_and_renewal_exclude_each_other(db).await;
    assert_schema_check_follows_search_path(db, &database.url().expect("url")).await;
    assert_takeover_waits_for_open_guarded_transaction(
        db,
        &LockWaitProbe {
            holder_id_sql: "SELECT pg_backend_pid()::bigint",
            blocked_by_holder_sql: "SELECT COUNT(*)::bigint FROM pg_stat_activity \
                                    WHERE {holder} = ANY(pg_blocking_pids(pid))",
        },
    )
    .await;
    database.cleanup().await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn mysql_runtime_lease_table() {
    contract(Backend::MySql).await;
    let database = TestDatabase::new(Backend::MySql).await;
    migrated(&database).await;
    let db = &database.db;
    assert_generations_and_stale_writes(db).await;
    assert_one_winner_per_takeover(db).await;
    assert_one_winner_for_same_owner_reacquire(db).await;
    assert_takeover_and_renewal_exclude_each_other(db).await;
    assert_takeover_waits_for_open_guarded_transaction(
        db,
        &LockWaitProbe {
            holder_id_sql: "SELECT CAST(CONNECTION_ID() AS SIGNED)",
            blocked_by_holder_sql: "SELECT CAST(COUNT(*) AS SIGNED) FROM sys.innodb_lock_waits \
                                    WHERE blocking_pid = {holder}",
        },
    )
    .await;
    database.cleanup().await;
}

/// The store's domain is the set's: the one constant.
#[test]
fn the_store_and_the_set_share_the_domain() {
    assert_eq!(<RuntimeLeaseDbStore as ForgeStore>::DOMAIN, DOMAIN);
    assert_eq!(migrations().domain(), &DOMAIN);
}

/// The release schema snapshot of the runtime lease table
/// (`schema/<backend>/aster_forge_runtime_leases.sql`, #169): it matches what the set creates,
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
