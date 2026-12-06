//! Driver races on `PostgreSQL` and `MySQL` (feature `database-container-tests`).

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

/// A store over `db` whose clock reads `now` (#286): what `current_holder` reads.
pub(super) async fn store_reading(
    db: &DatabaseConnection,
    now: DateTime<Utc>,
) -> RuntimeLeaseDbStore {
    let ready = SchemaPreflight::new(db)
        .require::<RuntimeLeaseDbStore>()
        .run()
        .await
        .expect("preflight")
        .with_clock(std::sync::Arc::new(ManualClock::new(now)));
    RuntimeLeaseDbStore::connect(&ready).expect("store")
}

/// Who holds `lease` when the store's clock reads `now`.
pub(super) async fn holder_at(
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
    guarded_write(&store, db, &fence("node-a", 1), 1)
        .await
        .expect("current leader writes");

    let later = now + chrono::Duration::seconds(5);
    assert_eq!(
        acquire(&store, "node-b", later, 30).await,
        RuntimeLeaseAcquire::Acquired { generation: 2 }
    );
    let stale = guarded_write(&store, db, &fence("node-a", 1), 2)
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
    guarded_write(&store, db, &fence("node-b", 2), 3)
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
    guarded_write(&store, db, &fence("node-c", 3), 4)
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
        store
            .check_fence_in(txn, &fence("node-a", 1))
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
            format!("SELECT generation FROM aster_forge_runtime_leases WHERE lease_id = '{LEASE}'"),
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

/// `PostgreSQL`: the sessions whose blockers include the holder.
pub(super) const POSTGRES_LOCK_WAITS: LockWaitProbe = LockWaitProbe {
    holder_id_sql: "SELECT pg_backend_pid()::bigint",
    blocked_by_holder_sql: "SELECT COUNT(*)::bigint FROM pg_stat_activity \
                            WHERE {holder} = ANY(pg_blocking_pids(pid))",
};

/// `MySQL`: the lock waits whose blocking thread is the holder's session, read from
/// `performance_schema.data_lock_waits`, which the lock system fills live. Never
/// `information_schema.innodb_trx` or `sys.innodb_lock_waits` (which joins it): `InnoDB` serves
/// that table from a cache refreshed only when its last read is more than 100 ms old, so these
/// 20 ms polls keep the first poll's snapshot and miss a wait that starts after it (#270).
pub(super) const MYSQL_LOCK_WAITS: LockWaitProbe = LockWaitProbe {
    holder_id_sql: "SELECT CAST(CONNECTION_ID() AS SIGNED)",
    blocked_by_holder_sql: "SELECT CAST(COUNT(*) AS SIGNED) \
                            FROM performance_schema.data_lock_waits w \
                            JOIN performance_schema.threads t \
                            ON t.THREAD_ID = w.BLOCKING_THREAD_ID \
                            WHERE t.PROCESSLIST_ID = {holder}",
};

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
        store.check_fence_in(txn, &leader_a).await?;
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
        guarded_write(&store, db, &leader_a, 2)
            .await
            .expect_err("after the takeover the old fence is stale")
            .is_superseded()
    );
}

/// The deterministic version of the stale-read race (#280): a takeover reads the expired row
/// (generation 1) and pauses before its compare-and-set (`runtime_lease_acquire.after_read`);
/// only then does the old leader open its guarded transaction, whose fence check still passes.
/// Released, the takeover's compare-and-set waits for that transaction's row lock (seen blocked
/// by the holder's own session, and not finished), so the guarded write commits first; then the
/// takeover lands on generation 2, the old fence is refused and the new owner is the current
/// holder. Without the lock in `check_fence_in` the takeover finishes while the guarded
/// transaction is open, and this fails.
pub(super) async fn assert_a_takeover_that_read_first_waits_for_the_guarded_transaction(
    db: &DatabaseConnection,
    probe: &LockWaitProbe,
) {
    use aster_forge_db::interleave::Scenario;

    reset(db).await;
    let store = races_store(db).await;
    let start = utc("2026-06-01T12:00:00Z");
    assert_eq!(
        acquire(&store, "node-a", start, 1).await,
        RuntimeLeaseAcquire::Acquired { generation: 1 }
    );
    let later = start + chrono::Duration::seconds(5);
    let leader_a = fence("node-a", 1);

    let scenario = Scenario::new();
    let after_read = scenario
        .arm("runtime_lease_acquire.after_read")
        .expect("arm");
    let claimant = store.clone();
    let takeover = scenario.spawn("takeover", async move {
        acquire(&claimant, "node-b", later, 30).await
    });
    let paused = after_read.reached().await.expect("the takeover has read");

    let holder_id = std::sync::Mutex::new(None);
    let locked = Notify::new();
    let release_holder = Notify::new();
    let guarded = with_transaction(db, async |txn| {
        store.check_fence_in(txn, &leader_a).await?;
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
        paused.release();
        loop {
            tokio::time::sleep(Duration::from_millis(20)).await;
            assert!(
                !takeover.is_finished(),
                "the takeover finished while the guarded transaction was open"
            );
            if scalar(db, &blocked_sql).await > 0 {
                break;
            }
        }
        release_holder.notify_one();
    };
    let (guarded, ()) = tokio::time::timeout(COORDINATION_TIMEOUT, async {
        tokio::join!(guarded, contender)
    })
    .await
    .expect("coordinated takeover should finish");

    guarded.expect("the guarded write commits before the takeover");
    assert_eq!(
        takeover.join().await.expect("takeover task"),
        RuntimeLeaseAcquire::Acquired { generation: 2 }
    );
    assert_eq!(guarded_rows(db).await, vec![1]);
    assert!(matches!(
        guarded_write(&store, db, &leader_a, 2)
            .await
            .expect_err("after the takeover the old fence is stale"),
        RuntimeLeaseFenceError::Superseded {
            held: 1,
            current: Some(2)
        }
    ));
    assert_eq!(
        holder_at(db, LEASE, later).await,
        Some(RuntimeLeaseOwner {
            owner_id: owner("node-b").to_string(),
            generation: 2,
            expires_at: later + chrono::Duration::seconds(30),
        })
    );
}

/// `current_holder` is a plain read: while a guarded transaction holds the lease row
/// (`check_fence_in`, `FOR UPDATE`), it answers on another connection without waiting for that
/// lock. The holder releases its transaction only after the read returned (or timed out), so a
/// locking read could never finish in time.
pub(super) async fn assert_current_holder_does_not_wait_for_the_fence_lock(
    db: &DatabaseConnection,
) {
    reset(db).await;
    let store = races_store(db).await;
    let start = utc("2026-06-01T12:00:00Z");
    let reading = store_reading(db, start).await;
    assert_eq!(
        acquire(&store, "node-a", start, 30).await,
        RuntimeLeaseAcquire::Acquired { generation: 1 }
    );
    let locked = Notify::new();
    let release_holder = Notify::new();
    let guarded = with_transaction(db, async |txn| {
        store.check_fence_in(txn, &fence("node-a", 1)).await?;
        locked.notify_one();
        release_holder.notified().await;
        Ok::<_, RuntimeLeaseFenceError>(())
    });
    let reader = async {
        locked.notified().await;
        let read =
            tokio::time::timeout(Duration::from_secs(5), reading.current_holder(LEASE)).await;
        release_holder.notify_one();
        read
    };
    let (guarded, read) = tokio::time::timeout(COORDINATION_TIMEOUT, async {
        tokio::join!(guarded, reader)
    })
    .await
    .expect("coordinated read should finish");
    guarded.expect("the guarded transaction commits");
    assert_eq!(
        read.expect("current_holder does not wait for the fence's row lock")
            .expect("current_holder reads"),
        Some(RuntimeLeaseOwner {
            owner_id: owner("node-a").to_string(),
            generation: 1,
            expires_at: start + chrono::Duration::seconds(30),
        })
    );
}

/// The schema check resolves the table through the connection's `search_path`, the same way the
/// unqualified lease SQL does.
pub(super) async fn assert_schema_check_follows_search_path(db: &DatabaseConnection, url: &str) {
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
