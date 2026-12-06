//! The runtime lease table through its public API, on every backend (`SQLite` always;
//! `PostgreSQL` and `MySQL` with `database-container-tests`). Tables are created only by this
//! crate's migrations, through `run_product_migrations`.
//!
//! - **Startup contract**: the runtime set yields a `ForgeReady` the store connects from; without
//!   it, or with a column missing, startup fails naming exactly the gap; extending the domain
//!   twice is refused before any database access; history entries the build does not know are
//!   refused as unknown; the schema check follows the `PostgreSQL` search path.
//! - **Facade**: acquire, the fence check after a takeover, release, the current holder; and on
//!   `PostgreSQL` and `MySQL` the driver-dependent races: generations and stale writes, one winner
//!   per takeover, same-owner reacquisition, takeover against renewal, a takeover waiting for an
//!   open guarded transaction (also one that read the row before the transaction began), and the
//!   current holder read past that transaction's row lock (`SQLite` serializes writers; its
//!   semantics are the unit tests').
//! - **Adoption**: the legacy `runtime_leases` table discarded or imported by `legacy::import()`.

mod common;

use aster_forge_db::schema::{
    ForgeReady, ForgeStore, SchemaCheckError, SchemaGap, SchemaPreflight, SchemaPreflightError,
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
    RuntimeLeaseFenceError, RuntimeLeaseOwner, RuntimeLeaseStore, RuntimeLeaseStoreError, legacy,
    migrations,
};
use aster_forge_utils::id::RuntimeId;
use aster_forge_utils::time::ManualClock;
use chrono::{DateTime, Utc};
use common::{Backend, NoProduct, TestDatabase, lock, migrate_runtime};
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};
use sea_orm_migration::prelude::*;

const TABLE: &str = "aster_forge_runtime_leases";
const LEASE: &str = "forge.lease.test";

/// The runtime id of test owner `name`: `runtime-`, the hex of `name`'s bytes, zero-padded to 32
/// digits (names up to 16 bytes), so distinct names are distinct ids.
fn owner(name: &str) -> RuntimeId {
    let hex: String = name
        .bytes()
        .flat_map(|byte| [byte >> 4, byte & 0x0f])
        .filter_map(|nibble| char::from_digit(u32::from(nibble), 16))
        .collect();
    assert!(hex.len() <= 32, "test owner name too long: {name}");
    RuntimeId::parse(&format!("runtime-{hex:0<32}")).expect("a valid runtime id")
}

fn fence(owner_id: &str, generation: i64) -> RuntimeLeaseFence {
    RuntimeLeaseFence {
        lease_id: LEASE.to_string(),
        owner_id: owner(owner_id),
        generation,
    }
}

/// The wall-clock time the tests start at.
fn start() -> DateTime<Utc> {
    DateTime::from_timestamp(1_800_000_000, 0).expect("a valid time")
}

/// A store and the clock set on the `ForgeReady` it was connected from. Every lease write reads
/// that clock, so the helpers set it to the time the write happens at; clones share the store's
/// pool and the clock, so concurrent writes of one scenario happen at one time.
#[derive(Clone)]
struct Leases {
    store: RuntimeLeaseDbStore,
    clock: ManualClock,
}

impl Leases {
    fn connect(ready: &ForgeReady) -> Self {
        let clock = ManualClock::new(start());
        let ready = ready.clone().with_clock(std::sync::Arc::new(clock.clone()));
        Self {
            store: RuntimeLeaseDbStore::connect(&ready).expect("store"),
            clock,
        }
    }

    async fn try_acquire(
        &self,
        owner_id: &RuntimeId,
        at: DateTime<Utc>,
        ttl_secs: u64,
    ) -> Result<RuntimeLeaseAcquire, RuntimeLeaseStoreError> {
        self.try_acquire_lease(LEASE, owner_id, at, ttl_secs).await
    }

    async fn try_acquire_lease(
        &self,
        lease_id: &str,
        owner_id: &RuntimeId,
        at: DateTime<Utc>,
        ttl_secs: u64,
    ) -> Result<RuntimeLeaseAcquire, RuntimeLeaseStoreError> {
        self.clock.set(at);
        self.store
            .try_acquire(RuntimeLeaseClaim {
                lease_id,
                owner_id,
                ttl: std::time::Duration::from_secs(ttl_secs),
            })
            .await
    }

    /// Renews `fence` at `at` for the TTL `expires_at - at` (the store reads `at` truncated to
    /// microseconds, and adds the TTL to that).
    async fn renew(
        &self,
        fence: &RuntimeLeaseFence,
        at: DateTime<Utc>,
        expires_at: DateTime<Utc>,
    ) -> Result<bool, RuntimeLeaseStoreError> {
        self.clock.set(at);
        let ttl = (expires_at - at).to_std().expect("a positive TTL");
        self.store.renew(fence, ttl).await
    }

    async fn release(
        &self,
        fence: &RuntimeLeaseFence,
        at: DateTime<Utc>,
    ) -> Result<(), RuntimeLeaseStoreError> {
        self.clock.set(at);
        self.store.release(fence).await
    }
}

async fn acquire(
    store: &Leases,
    owner_id: &str,
    now: DateTime<Utc>,
    ttl_secs: u64,
) -> RuntimeLeaseAcquire {
    store
        .try_acquire(&owner(owner_id), now, ttl_secs)
        .await
        .expect("acquire should query")
}

/// One guarded write on `db` (the database `store` was verified on): the fence check, then an
/// insert, in one transaction.
async fn guarded_write(
    store: &Leases,
    db: &DatabaseConnection,
    fence: &RuntimeLeaseFence,
    id: i64,
) -> Result<(), RuntimeLeaseFenceError> {
    with_transaction(db, async |txn| {
        store.store.check_fence_in(txn, fence).await?;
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

/// A store over `db` whose clock reads `now` (#286): what `current_holder` reads.
async fn store_reading(db: &DatabaseConnection, now: DateTime<Utc>) -> RuntimeLeaseDbStore {
    let ready = SchemaPreflight::new(db)
        .require::<RuntimeLeaseDbStore>()
        .run()
        .await
        .expect("preflight")
        .with_clock(std::sync::Arc::new(ManualClock::new(now)));
    RuntimeLeaseDbStore::connect(&ready).expect("store")
}

/// Who holds `lease` when the store's clock reads `now`.
async fn holder_at(
    db: &DatabaseConnection,
    lease: &str,
    now: DateTime<Utc>,
) -> Option<RuntimeLeaseOwner> {
    store_reading(db, now)
        .await
        .current_holder(lease)
        .await
        .expect("current_holder reads")
}

/// The runtime set plus a product table for guarded writes.
async fn migrated(database: &TestDatabase) -> Leases {
    let store = Leases::connect(&migrate_runtime(&database.db).await.expect("migrate"));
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
    let store = Leases::connect(&ready);
    assert_eq!(
        acquire(&store, "node-a", start(), 30).await,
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
    let now = start();
    assert_eq!(
        acquire(&store, "node-a", now, 1).await,
        RuntimeLeaseAcquire::Acquired { generation: 1 }
    );
    guarded_write(&store, db, &fence("node-a", 1), 1)
        .await
        .expect("the leader writes");
    let later = now + chrono::Duration::seconds(5);
    assert_eq!(
        acquire(&store, "node-b", later, 30).await,
        RuntimeLeaseAcquire::Acquired { generation: 2 }
    );
    assert!(matches!(
        guarded_write(&store, db, &fence("node-a", 1), 2)
            .await
            .expect_err("superseded"),
        RuntimeLeaseFenceError::Superseded {
            held: 1,
            current: Some(2)
        }
    ));
    guarded_write(&store, db, &fence("node-b", 2), 3)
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

/// `current_holder` (#280) on a lease's whole life: `None` without a row; the holder's owner,
/// generation and stored expiry while the lease runs; `None` from the expiry on (the takeover
/// boundary, compared at the stored microsecond precision, so a sub-microsecond `now` just before
/// it still sees the holder); the new holder after a takeover; `None` after a release, for any
/// `now` after the Unix epoch (the release marker), however far the reader's clock lags. Another
/// owner's claim agrees with it: standby exactly while there is a holder, carrying the same
/// holder.
async fn current_holder_follows_expiry_takeover_and_release(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = migrated(&database).await;
    let holder = async |now: DateTime<Utc>| holder_at(&database.db, LEASE, now).await;
    let given = utc("2026-06-01T12:00:00.123456789Z");
    let stored = utc("2026-06-01T12:00:00.123456Z");
    assert_eq!(holder(given).await, None, "no row, no holder");

    assert_eq!(
        acquire(&store, "node-a", given, 30).await,
        RuntimeLeaseAcquire::Acquired { generation: 1 }
    );
    let expiry = stored + chrono::Duration::seconds(30);
    let node_a = RuntimeLeaseOwner {
        owner_id: owner("node-a").to_string(),
        generation: 1,
        expires_at: expiry,
    };
    assert_eq!(holder(given).await, Some(node_a.clone()));
    assert_eq!(
        holder_at(&database.db, "forge.lease.other", given).await,
        None,
        "another lease id has no holder"
    );
    let just_before = expiry - chrono::Duration::nanoseconds(1);
    assert_eq!(holder(just_before).await, Some(node_a.clone()));
    assert_eq!(
        acquire(&store, "node-b", just_before, 30).await,
        RuntimeLeaseAcquire::Standby {
            owner: Some(node_a.clone())
        },
        "a claim just before the expiry stays standby on the same holder"
    );
    assert_eq!(holder(expiry).await, None, "expired at the expiry itself");

    // At the expiry the lease is free: another owner takes it over, and is the holder.
    assert_eq!(
        acquire(&store, "node-b", expiry, 60).await,
        RuntimeLeaseAcquire::Acquired { generation: 2 }
    );
    let node_b = RuntimeLeaseOwner {
        owner_id: owner("node-b").to_string(),
        generation: 2,
        expires_at: expiry + chrono::Duration::seconds(60),
    };
    assert_eq!(holder(expiry).await, Some(node_b.clone()));
    assert_eq!(
        holder(given).await,
        Some(node_b),
        "a reader whose clock lags still sees the stored holder"
    );

    store
        .release(&fence("node-b", 2), expiry)
        .await
        .expect("release");
    assert_eq!(holder(expiry).await, None, "released");
    assert_eq!(
        holder(utc("1971-01-01T00:00:00Z")).await,
        None,
        "a released lease has no holder for a reader whose clock lags by decades"
    );
    database.cleanup().await;
}

// --- Stored values and the insert (#211) ----------------------------------------------------------

fn utc(text: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(text)
        .expect("timestamp")
        .to_utc()
}

/// A store over `db`, verified by the preflight a runtime-only consumer runs.
async fn store_on(db: &DatabaseConnection) -> Leases {
    Leases::connect(
        &SchemaPreflight::new(db)
            .require::<RuntimeLeaseDbStore>()
            .run()
            .await
            .expect("preflight"),
    )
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
                owner_id: owner("node-a").to_string(),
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
                    owner_id: owner("node-a").to_string(),
                    generation: 1,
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
    store: &Leases,
    contender: &Leases,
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
            owner_id: owner("node-a").to_string(),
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
            owner_id: owner("node-a").to_string(),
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
            owner_id: owner("node-b").to_string(),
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
        acquire(&store, "node-a", start(), 30).await,
        RuntimeLeaseAcquire::Acquired { generation: 1 }
    );
    assert_eq!(log.take(), [DbQueryKind::Insert], "the first acquisition");
    // A takeover is not a first acquisition: it reads the row, then updates it.
    let later = start() + chrono::Duration::minutes(5);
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
    let now = start();
    let acquisition = scenario.spawn("acquire", async move {
        claimant.try_acquire(&owner("node-a"), now, 30).await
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
        .try_acquire_lease("forge.lease.other", &owner("node-b"), now, 30)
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
        (owner("node-a").as_str(), 1),
        "the returned fence is the stored one"
    );
    assert_fence_current(&store, &database.db, &fence("node-a", 1)).await;
    locker.close().await.expect("close");
    store_db.close().await.expect("close");
    database.cleanup().await;
}

/// Owner ids compare byte for byte on every backend. A runtime id is lowercase, but a stored
/// owner may not be: a row imported from the legacy table keeps the id it had. The holder's row
/// here carries `node-a`'s id in upper case; the claimant `node-a` reads it expired and pauses
/// before its compare-and-set (`runtime_lease_acquire.after_read`), and the holder renews
/// meanwhile. The takeover then matches neither the owner (another id) nor expiry, so it does
/// not happen: under a case-insensitive `owner_id` (`MySQL`'s default collation) it took the
/// renewed lease over. `node-a`'s fence never renews or releases the holder's lease either.
async fn owner_ids_differing_in_case_are_different_owners(backend: Backend) {
    use aster_forge_db::interleave::Scenario;

    let database = TestDatabase::new(backend).await;
    let store = migrated(&database).await;
    let start = utc("2026-06-01T12:00:00Z");
    assert_eq!(
        acquire(&store, "node-a", start, 1).await,
        RuntimeLeaseAcquire::Acquired { generation: 1 }
    );
    let holder = owner("node-a").as_str().to_uppercase();
    update_lease(
        &database.db,
        "owner_id",
        sea_orm::Value::from(holder.clone()),
    )
    .await;
    let later = start + chrono::Duration::seconds(5);

    let scenario = Scenario::new();
    let after_read = scenario
        .arm("runtime_lease_acquire.after_read")
        .expect("arm");
    let claimant = store.clone();
    let takeover = scenario.spawn("takeover", async move {
        acquire(&claimant, "node-a", later, 30).await
    });
    let paused = after_read.reached().await.expect("paused after the read");
    // The holder renews its expired, untaken lease.
    update_lease(
        &database.db,
        "expires_at",
        sea_orm::Value::from(later + chrono::Duration::seconds(30)),
    )
    .await;
    paused.release();
    assert_eq!(
        takeover.join().await.expect("takeover task"),
        RuntimeLeaseAcquire::Standby {
            owner: Some(RuntimeLeaseOwner {
                owner_id: holder.clone(),
                generation: 1,
                expires_at: later + chrono::Duration::seconds(30),
            }),
        },
        "a renewed lease is not taken over by an owner id differing only in case"
    );

    assert!(
        !store
            .renew(
                &fence("node-a", 1),
                later,
                later + chrono::Duration::seconds(60)
            )
            .await
            .expect("renew"),
        "another owner's fence does not renew"
    );
    store
        .release(&fence("node-a", 1), later)
        .await
        .expect("release");
    let row = stored_lease(&database.db).await;
    assert_eq!(
        (row.owner_id.as_str(), row.generation, row.expires_at),
        (holder.as_str(), 1, later + chrono::Duration::seconds(30)),
        "another owner's fence does not release"
    );
    database.cleanup().await;
}

/// Sets `column` of the one lease row to `value` outside the store, as data an older release
/// wrote.
async fn update_lease(db: &DatabaseConnection, column: &str, value: sea_orm::Value) {
    let update = Query::update()
        .table(Alias::new(TABLE))
        .value(Alias::new(column), value)
        .to_owned();
    db.execute(&update).await.expect("update the lease row");
}

/// The returned fence passes the fence check in a fresh transaction.
async fn assert_fence_current(store: &Leases, db: &DatabaseConnection, fence: &RuntimeLeaseFence) {
    with_transaction(db, async |txn| store.store.check_fence_in(txn, fence).await)
        .await
        .expect("the returned fence is current");
}

// --- Driver races (`PostgreSQL` and `MySQL`) -----------------------------------------------------

#[cfg(feature = "database-container-tests")]
#[path = "runtime_lease_table/races.rs"]
mod races;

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
    #[expect(
        clippy::disallowed_methods,
        reason = "seeds the pre-adoption product schema, which predates the Forge migrations"
    )]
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
    let store = Leases::connect(&ready);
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
    #[expect(
        clippy::disallowed_methods,
        reason = "seeds the pre-adoption product schema, which predates the Forge migrations"
    )]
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
    let store = Leases::connect(&ready);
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
    current_holder_follows_expiry_takeover_and_release(backend).await;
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
    assert_takeover_waits_for_open_guarded_transaction(db, &POSTGRES_LOCK_WAITS).await;
    assert_a_takeover_that_read_first_waits_for_the_guarded_transaction(db, &POSTGRES_LOCK_WAITS)
        .await;
    assert_current_holder_does_not_wait_for_the_fence_lock(db).await;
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
    assert_takeover_waits_for_open_guarded_transaction(db, &MYSQL_LOCK_WAITS).await;
    assert_a_takeover_that_read_first_waits_for_the_guarded_transaction(db, &MYSQL_LOCK_WAITS)
        .await;
    assert_current_holder_does_not_wait_for_the_fence_lock(db).await;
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
