//! Real-driver coverage for runtime lease generations and fenced writes.
//!
//! `SQLite` semantics are covered by the module's unit tests; these tests prove
//! the `PostgreSQL`/`MySQL` paths, including that a takeover waits for an open
//! guarded transaction instead of racing it.

use std::sync::OnceLock;
use std::time::Duration;

use aster_forge_db::runtime_lease::{
    RuntimeLeaseDbStore, RuntimeLeaseFenceError, add_runtime_lease_generation_column,
    check_runtime_lease_fence, create_runtime_leases_table,
};
use aster_forge_db::transaction::with_transaction;
use aster_forge_db::{DatabaseConfig, DbError, connect};
use aster_forge_runtime::{
    RuntimeLeaseAcquire, RuntimeLeaseClaim, RuntimeLeaseFence, RuntimeLeaseStore,
};
use aster_forge_test::{
    mysql::MysqlTestContainer, postgres::PostgresTestContainer, suite::TestContainerSuite,
};
use chrono::{DateTime, Utc};
use sea_orm::{ConnectionTrait, DatabaseConnection, Statement};
use tokio::sync::Notify;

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

/// Applies the schema the way a product migration list does.
async fn migrate(db: &DatabaseConnection) {
    db.execute(&create_runtime_leases_table(db.get_database_backend()))
        .await
        .expect("runtime leases table");
    db.execute(&add_runtime_lease_generation_column())
        .await
        .expect("generation column");
    db.execute_unprepared("CREATE TABLE guarded_writes (id BIGINT PRIMARY KEY)")
        .await
        .expect("guarded writes table");
}

async fn reset(db: &DatabaseConnection) {
    db.execute_unprepared("DELETE FROM runtime_leases")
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

    // Clean handoff: release keeps the generation, the next owner gets 3.
    store
        .release(&fence("node-b", 2), later)
        .await
        .expect("release");
    assert_eq!(
        acquire(&store, "node-c", later, 30).await,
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
                format!("SELECT generation FROM runtime_leases WHERE lease_id = '{LEASE}'"),
            ))
            .await
            .expect("generation query")
            .expect("lease row")
            .try_get_by_index::<i64>(0)
            .expect("generation");
        assert_eq!(stored, expected_generation);
    }
}

/// A takeover that starts while the old leader's guarded transaction is open
/// waits for it: the guarded write commits first, then the takeover gets the
/// next generation and the old fence is rejected from then on.
async fn assert_takeover_waits_for_open_guarded_transaction(
    db: &DatabaseConnection,
    lock_waiters_sql: &'static str,
) {
    reset(db).await;
    let store = RuntimeLeaseDbStore::new(db.clone());
    let now = Utc::now();
    acquire(&store, "node-a", now - chrono::Duration::seconds(60), 1).await;
    let leader_a = fence("node-a", 1);
    let locked = Notify::new();
    let release_holder = Notify::new();

    let holder = with_transaction(db, async |txn| {
        check_runtime_lease_fence(txn, &leader_a).await?;
        locked.notify_one();
        release_holder.notified().await;
        txn.execute_unprepared("INSERT INTO guarded_writes (id) VALUES (1)")
            .await
            .map_err(DbError::from)?;
        Ok::<_, RuntimeLeaseFenceError>(())
    });
    let contender = async {
        locked.notified().await;
        let takeover = acquire(&store, "node-b", Utc::now(), 30);
        let observer = async {
            // The takeover must be blocked on the lease row lock, observed
            // through the server's lock-wait view rather than a fixed sleep.
            loop {
                let waiting = db
                    .query_one_raw(Statement::from_string(
                        db.get_database_backend(),
                        lock_waiters_sql,
                    ))
                    .await
                    .expect("lock wait query")
                    .expect("count row")
                    .try_get_by_index::<i64>(0)
                    .expect("count");
                if waiting > 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            release_holder.notify_one();
        };
        let (result, ()) = tokio::join!(takeover, observer);
        result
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
    assert_takeover_and_renewal_exclude_each_other(&db).await;
    assert_takeover_waits_for_open_guarded_transaction(
        &db,
        "SELECT COUNT(*)::bigint FROM pg_stat_activity \
         WHERE wait_event_type = 'Lock' AND datname = current_database()",
    )
    .await;

    db.close().await.expect("pool should close");
    database.cleanup().await;
}

#[tokio::test]
async fn mysql_runtime_lease_generations_and_fencing() {
    let container = MysqlTestContainer::start(test_suite()).await;
    let name = format!("forge_runtime_lease_{}", std::process::id());
    container.create_shared_database(&name).await;
    let db = pool(&container.database_url(&name)).await;
    migrate(&db).await;

    assert_generations_and_stale_writes(&db).await;
    assert_one_winner_per_takeover(&db).await;
    assert_takeover_and_renewal_exclude_each_other(&db).await;
    assert_takeover_waits_for_open_guarded_transaction(
        &db,
        "SELECT CAST(COUNT(*) AS SIGNED) FROM information_schema.innodb_trx \
         WHERE trx_state = 'LOCK WAIT'",
    )
    .await;

    db.close().await.expect("pool should close");
    container.drop_shared_database(&name).await;
}
