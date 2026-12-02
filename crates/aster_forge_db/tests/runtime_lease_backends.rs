//! Real-driver coverage for runtime lease generations and fenced writes.
//!
//! `SQLite` semantics are covered by the module's unit tests; these tests prove
//! the `PostgreSQL`/`MySQL` paths, including that a takeover waits for an open
//! guarded transaction instead of racing it.

use std::sync::OnceLock;
use std::time::Duration;

use aster_forge_db::lock::LockingSelect;
use aster_forge_db::runtime_lease::{
    Entity, RuntimeLeaseDbStore, RuntimeLeaseFenceError, RuntimeLeaseStoreError,
    check_runtime_lease_fence,
};
use aster_forge_db::transaction::with_transaction;
use aster_forge_db::{DatabaseConfig, DbError};
use aster_forge_runtime::{
    RuntimeLeaseAcquire, RuntimeLeaseClaim, RuntimeLeaseFence, RuntimeLeaseStore,
};
use aster_forge_test::{
    mysql::MysqlTestContainer, postgres::PostgresTestContainer, suite::TestContainerSuite,
};
use chrono::{DateTime, Utc};
use sea_orm::{ConnectionTrait, DatabaseConnection, EntityTrait, Statement};
use tokio::sync::Notify;

/// Opens the writer only, as these tests need a bare connection.
async fn connect(config: &DatabaseConfig) -> aster_forge_db::Result<sea_orm::DatabaseConnection> {
    aster_forge_db::Database::connect(config)
        .open()
        .await
        .map(|handles| handles.writer().clone())
}

const LEASE: &str = "forge.lease.test";
/// Upper bound for a coordinated two-connection scenario.
const COORDINATION_TIMEOUT: Duration = Duration::from_secs(30);

fn test_suite() -> &'static TestContainerSuite {
    static SUITE: OnceLock<TestContainerSuite> = OnceLock::new();
    SUITE.get_or_init(|| TestContainerSuite::new("asterforge-db-runtime-lease"))
}

async fn pool(url: &str) -> DatabaseConnection {
    connect(&DatabaseConfig {
        url: url.into(),
        pool_size: 12,
        retry_count: 0,
    })
    .await
    .expect("test database should connect")
}

/// Creates the current `aster_forge_runtime_leases` shape plus a table for guarded writes.
async fn migrate(db: &DatabaseConnection) {
    // The current shape; the migration path itself is covered by
    // aster_forge_db_migration's container tests.
    db.execute(&sea_orm::Schema::new(db.get_database_backend()).create_table_from_entity(Entity))
        .await
        .expect("runtime leases table");
    if db.get_database_backend() == sea_orm::DatabaseBackend::MySql {
        // The entity maps `DateTimeUtc` to `TIMESTAMP`; the Forge migration stores `DATETIME(6)`,
        // which (unlike `TIMESTAMP`) holds the Unix epoch that release writes.
        let columns = db
            .query_all_raw(Statement::from_string(
                sea_orm::DatabaseBackend::MySql,
                "SELECT column_name, is_nullable FROM information_schema.columns \
                 WHERE table_schema = DATABASE() AND table_name = 'aster_forge_runtime_leases' \
                 AND data_type = 'timestamp'",
            ))
            .await
            .expect("timestamp columns");
        for column in columns {
            let name: String = column.try_get_by_index(0).expect("column name");
            let nullable: String = column.try_get_by_index(1).expect("nullability");
            let null = if nullable == "YES" {
                "NULL"
            } else {
                "NOT NULL"
            };
            db.execute_unprepared(&format!(
                "ALTER TABLE aster_forge_runtime_leases MODIFY `{name}` DATETIME(6) {null}"
            ))
            .await
            .expect("datetime(6) column");
        }
    }
    db.execute_unprepared("CREATE TABLE guarded_writes (id BIGINT PRIMARY KEY)")
        .await
        .expect("guarded writes table");
}

async fn reset(db: &DatabaseConnection) {
    db.execute_unprepared("DELETE FROM aster_forge_runtime_leases")
        .await
        .expect("clear leases");
    db.execute_unprepared("DELETE FROM guarded_writes")
        .await
        .expect("clear writes");
}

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

/// Generations move on every acquisition and never on renewal or release; a
/// stale leader's guarded write is rolled back and the new leader's succeeds.
async fn assert_generations_and_stale_writes(db: &DatabaseConnection) {
    reset(db).await;
    let store = RuntimeLeaseDbStore::new(db.clone());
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
async fn assert_one_winner_per_takeover(db: &DatabaseConnection) {
    reset(db).await;
    let store = RuntimeLeaseDbStore::new(db.clone());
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
async fn assert_one_winner_for_same_owner_reacquire(db: &DatabaseConnection) {
    for _ in 0..10 {
        reset(db).await;
        let store = RuntimeLeaseDbStore::new(db.clone());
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
async fn assert_same_owner_contenders_reading_one_generation_have_one_winner(
    db: &DatabaseConnection,
) {
    reset(db).await;
    let store = RuntimeLeaseDbStore::new(db.clone());
    acquire(&store, "node-a", Utc::now(), 30).await;
    let locked = Notify::new();
    let release_holder = Notify::new();

    let holder = with_transaction(db, async |txn| {
        Entity::find_by_id(LEASE.to_string())
            .one_for_update(txn)
            .await
            .map_err(DbError::from)?
            .ok_or_else(|| DbError::database_operation("lease row missing"))?;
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
async fn assert_generations_unique_and_stored(db: &DatabaseConnection, mut winners: Vec<i64>) {
    winners.sort_unstable();
    assert_eq!(winners.first(), Some(&2), "at least one contender wins");
    let expected: Vec<i64> = (2..).take(winners.len()).collect();
    assert_eq!(winners, expected, "no generation is handed out twice");
    let stored = db
        .query_one_raw(Statement::from_string(
            db.get_database_backend(),
            format!("SELECT generation FROM aster_forge_runtime_leases WHERE lease_id = '{LEASE}'"),
        ))
        .await
        .expect("generation query")
        .expect("lease row")
        .try_get_by_index::<i64>(0)
        .expect("generation");
    assert_eq!(Some(&stored), winners.last());
}

/// The schema check resolves `aster_forge_runtime_leases` through the connection's
/// `search_path`, the same way the unqualified lease SQL does.
async fn assert_schema_check_follows_search_path(db: &DatabaseConnection, url: &str) {
    let set_search_path = |path: &str| {
        format!(
            "DO $$ BEGIN EXECUTE format('ALTER DATABASE %I SET search_path = {path}', \
             current_database()); END $$"
        )
    };
    db.execute_unprepared("CREATE SCHEMA IF NOT EXISTS app")
        .await
        .expect("app schema");

    // current_schema() is `app`, but the table lives in `public`.
    db.execute_unprepared(&set_search_path("app, public"))
        .await
        .expect("search_path");
    let app_first = pool(url).await;
    let current = app_first
        .query_one_raw(Statement::from_string(
            app_first.get_database_backend(),
            "SELECT current_schema()",
        ))
        .await
        .expect("current schema")
        .expect("row")
        .try_get_by_index::<String>(0)
        .expect("schema name");
    assert_eq!(current, "app");
    RuntimeLeaseDbStore::new(app_first.clone())
        .verify_schema()
        .await
        .expect("the table is found through the search_path");
    app_first.close().await.expect("close");

    // Not on the search_path at all: the lease SQL could not see it either.
    db.execute_unprepared(&set_search_path("app"))
        .await
        .expect("search_path");
    let app_only = pool(url).await;
    let missing = RuntimeLeaseDbStore::new(app_only.clone())
        .verify_schema()
        .await
        .expect_err("table not resolvable");
    assert!(matches!(
        missing,
        RuntimeLeaseStoreError::SchemaOutdated(aster_forge_db::SchemaGap::Table(
            "aster_forge_runtime_leases"
        ))
    ));
    app_only.close().await.expect("close");
    db.execute_unprepared(
        "DO $$ BEGIN EXECUTE format('ALTER DATABASE %I RESET search_path', current_database()); \
         END $$",
    )
    .await
    .expect("reset search_path");
}

/// `MySQL` databases are process-scoped resources with unique names, so a
/// failed run leaves nothing a rerun collides with and the container reaps it.
async fn create_mysql_database(container: &MysqlTestContainer) -> String {
    static COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let name = format!(
        "forge_runtime_lease_{}_{}",
        std::process::id(),
        COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    container.remember_resource(&name);
    let root = sea_orm::Database::connect(container.root_url())
        .await
        .expect("mysql root");
    root.execute_unprepared(&format!("CREATE DATABASE `{name}`"))
        .await
        .expect("create database");
    root.close().await.expect("close root");
    name
}

async fn drop_mysql_database(container: &MysqlTestContainer, name: &str) {
    let root = sea_orm::Database::connect(container.root_url())
        .await
        .expect("mysql root");
    root.execute_unprepared(&format!("DROP DATABASE IF EXISTS `{name}`"))
        .await
        .expect("drop database");
    root.close().await.expect("close root");
    container.forget_resource(name);
}

/// A stale leader's renewal racing a takeover: exactly one of them wins, and
/// the stored generation agrees with the winner.
async fn assert_takeover_and_renewal_exclude_each_other(db: &DatabaseConnection) {
    for _ in 0..20 {
        reset(db).await;
        let store = RuntimeLeaseDbStore::new(db.clone());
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
struct LockWaitProbe {
    holder_id_sql: &'static str,
    /// `{holder}` is replaced by the holder's connection id.
    blocked_by_holder_sql: &'static str,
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
async fn assert_takeover_waits_for_open_guarded_transaction(
    db: &DatabaseConnection,
    probe: &LockWaitProbe,
) {
    reset(db).await;
    let store = RuntimeLeaseDbStore::new(db.clone());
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

#[tokio::test]
async fn postgres_runtime_lease_generations_and_fencing() {
    let container = PostgresTestContainer::start(test_suite()).await;
    let database = container.create_database("forge_runtime_lease").await;
    let db = pool(database.url()).await;
    migrate(&db).await;

    assert_generations_and_stale_writes(&db).await;
    assert_one_winner_per_takeover(&db).await;
    assert_one_winner_for_same_owner_reacquire(&db).await;
    assert_same_owner_contenders_reading_one_generation_have_one_winner(&db).await;
    assert_takeover_and_renewal_exclude_each_other(&db).await;
    assert_schema_check_follows_search_path(&db, database.url()).await;
    assert_takeover_waits_for_open_guarded_transaction(
        &db,
        &LockWaitProbe {
            holder_id_sql: "SELECT pg_backend_pid()::bigint",
            blocked_by_holder_sql: "SELECT COUNT(*)::bigint FROM pg_stat_activity \
                                    WHERE {holder} = ANY(pg_blocking_pids(pid))",
        },
    )
    .await;

    db.close().await.expect("pool should close");
    database.cleanup().await;
}

#[tokio::test]
async fn mysql_runtime_lease_generations_and_fencing() {
    let container = MysqlTestContainer::start(test_suite()).await;
    let name = create_mysql_database(&container).await;
    let db = pool(&container.database_url(&name)).await;
    migrate(&db).await;

    assert_generations_and_stale_writes(&db).await;
    assert_one_winner_per_takeover(&db).await;
    assert_one_winner_for_same_owner_reacquire(&db).await;
    assert_takeover_and_renewal_exclude_each_other(&db).await;
    assert_takeover_waits_for_open_guarded_transaction(
        &db,
        &LockWaitProbe {
            holder_id_sql: "SELECT CAST(CONNECTION_ID() AS SIGNED)",
            blocked_by_holder_sql: "SELECT CAST(COUNT(*) AS SIGNED) FROM sys.innodb_lock_waits \
                                    WHERE blocking_pid = {holder}",
        },
    )
    .await;

    db.close().await.expect("pool should close");
    drop_mysql_database(&container, &name).await;
}
