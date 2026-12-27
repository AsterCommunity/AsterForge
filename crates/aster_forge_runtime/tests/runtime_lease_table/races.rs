//! Driver races on `PostgreSQL` and `MySQL` (feature `database-container-tests`).

#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    reason = "test code: a panic fails the test"
)]

use super::*;
use aster_forge_db::testing::lock_wait::{Session, wait_for_lock_waiter};
use aster_forge_test::database::TestDatabase;
use std::time::Duration;
use tokio::sync::Notify;

/// Upper bound for a coordinated two-connection scenario.
const COORDINATION_TIMEOUT: Duration = Duration::from_secs(30);

/// A store over the already migrated `db`: the preflight a runtime-only consumer runs.
pub(super) async fn races_store(db: &DatabaseConnection) -> Leases {
    let (clock, process) = Leases::clock();
    let ready = SchemaPreflight::new(db, process)
        .require::<RuntimeLeaseDbStore>()
        .run()
        .await
        .expect("preflight");
    Leases::connect(&ready, clock)
}

pub(super) async fn reset(db: &DatabaseConnection) {
    db.execute_sql("DELETE FROM aster_forge_runtime_leases")
        .await
        .expect("clear leases");
    db.execute_sql("DELETE FROM guarded_writes")
        .await
        .expect("clear writes");
}

/// Generations move on every acquisition and never on renewal or release; a
/// stale leader's guarded write is rolled back and the new leader's succeeds.
pub(super) async fn assert_generations_and_stale_writes(db: &DatabaseConnection) {
    reset(db).await;
    let store = races_store(db).await;
    let now = start();
    assert_eq!(
        acquire(&store, "node-a", now, 1).await,
        acquired_by("node-a", 1, now, 1)
    );
    let at = now + chrono::Duration::milliseconds(500);
    assert_eq!(
        store
            .renew(&fence("node-a", 1), at, at + chrono::Duration::seconds(1))
            .await
            .expect("renew"),
        FencedWrite::Applied
    );
    guarded_write(&store, db, &fence("node-a", 1), 1)
        .await
        .expect("current leader writes");

    let later = now + chrono::Duration::seconds(5);
    assert_eq!(
        acquire(&store, "node-b", later, 30).await,
        acquired_by("node-b", 2, later, 30)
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
    assert_eq!(
        store
            .renew(&fence("node-a", 1), later, later)
            .await
            .expect("renew"),
        FencedWrite::Fenced,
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
    assert_eq!(
        store
            .renew(
                &fence("node-b", 2),
                later,
                later + chrono::Duration::seconds(30)
            )
            .await
            .expect("renew"),
        FencedWrite::Fenced,
        "a released lease is not renewable"
    );
    assert_eq!(
        acquire(&store, "node-c", later - chrono::Duration::seconds(10), 30).await,
        acquired_by("node-c", 3, later - chrono::Duration::seconds(10), 30)
    );
    guarded_write(&store, db, &fence("node-c", 3), 4)
        .await
        .expect("no false rejection after a clean handoff");
    assert_eq!(guarded_rows(db).await, vec![1, 3, 4]);
}

/// Two contenders read generation 1 (stopped at `runtime_lease_acquire.after_read`), a guarded
/// transaction of the holder then locks the row (`check_fence_in`), and both contenders are
/// released: each, on a connection of its own, queues its compare-and-set behind that lock (both
/// sessions seen waiting). When the holder commits, the database orders the two writes: exactly
/// one lands on generation 2; the other re-evaluates `generation = 1` against the winner's row,
/// matches nothing and stands by with the winner as holder. Which one wins is the database's
/// choice; the outcome is not.
///
/// `holder` acquired the lease at `acquired_at` for one second: before `start()` for a takeover
/// of an expired lease by two other owners, at `start()` for two reacquisitions by the holder
/// itself (`owner_or_expired` holds for both, so only the generation separates them).
pub(super) async fn assert_contenders_queued_behind_a_row_lock_have_one_winner(
    database: &TestDatabase,
    db: &DatabaseConnection,
    holder: &'static str,
    acquired_at: DateTime<Utc>,
    contenders: [&'static str; 2],
) {
    use aster_forge_db::testing::interleave::Scenario;

    reset(db).await;
    let store = races_store(db).await;
    assert_eq!(
        acquire(&store, holder, acquired_at, 1).await,
        acquired_by(holder, 1, acquired_at, 1)
    );
    let now = start();
    let scenario = Scenario::new();
    let after_read = scenario.arm(AFTER_READ).expect("arm");
    let mut sessions = Vec::new();
    let mut claimants = Vec::new();
    for (label, name) in ["first", "second"].into_iter().zip(contenders) {
        let (contender_db, session) = contender_connection(database).await;
        let contender_store = races_store(&contender_db).await;
        sessions.push(session);
        claimants
            .push(Claimant::read(&scenario, &after_read, &contender_store, label, name, now).await);
    }

    let locked = Notify::new();
    let release_holder = Notify::new();
    let guarded = with_transaction(db, async |txn| {
        // Fails here, with the lock error, rather than leaving the contenders waiting for
        // `locked` until the coordination timeout.
        let _fenced = store
            .store
            .check_fence_in(txn, &fence(holder, 1))
            .await
            .expect("the holder locks the lease row");
        locked.notify_one();
        release_holder.notified().await;
        Ok::<_, RuntimeLeaseFenceError>(())
    });
    let contenders_queue = async {
        locked.notified().await;
        let tasks: Vec<_> = claimants.into_iter().map(Claimant::resume).collect();
        // Joined in a task of its own, so the probe can poll it as the contender.
        let mut both = tokio::spawn(async move {
            let mut outcomes = Vec::new();
            for task in tasks {
                outcomes.push(task.join().await.expect("contender task"));
            }
            outcomes
        });
        wait_for_lock_waiter(
            db,
            &sessions,
            &mut both,
            "both compare-and-sets wait for the holder's row lock",
        )
        .await;
        release_holder.notify_one();
        both.await.expect("contenders")
    };
    let (guarded, outcomes) = tokio::time::timeout(COORDINATION_TIMEOUT, async {
        tokio::join!(guarded, contenders_queue)
    })
    .await
    .expect("coordinated race should finish");
    guarded.expect("the holder's guarded transaction commits");

    let winner = outcomes
        .iter()
        .position(|outcome| {
            matches!(
                outcome,
                RuntimeLeaseAcquire::Acquired { owner }
                    if owner.generation == 2 && owner.expires_at == claimed_until(now)
            )
        })
        .unwrap_or_else(|| panic!("one contender lands on generation 2: {outcomes:?}"));
    assert_eq!(
        outcomes[1 - winner],
        standby(contenders[winner], 2, claimed_until(now)),
        "the other stands by with the winner as holder: {outcomes:?}"
    );
    assert_eq!(
        held(db).await,
        holding(contenders[winner], 2, claimed_until(now))
    );
}

/// The row-locked race for a takeover of an expired lease by two other owners, and for two
/// reacquisitions by the holder of a live lease.
pub(super) async fn queued_contenders_have_one_winner(
    database: &TestDatabase,
    db: &DatabaseConnection,
) {
    assert_contenders_queued_behind_a_row_lock_have_one_winner(
        database,
        db,
        "node-old",
        start() - chrono::Duration::seconds(60),
        ["node-b", "node-c"],
    )
    .await;
    assert_contenders_queued_behind_a_row_lock_have_one_winner(
        database,
        db,
        "node-a",
        start(),
        ["node-a", "node-a"],
    )
    .await;
}

/// A connection of its own for a contender, and its session for the lock-wait probe.
async fn contender_connection(database: &TestDatabase) -> (DatabaseConnection, Session) {
    let db = second_connection(database).await;
    let session = Session::of(&db)
        .await
        .expect("session")
        .expect("a server session");
    (db, session)
}

/// A takeover that starts while the old leader's guarded transaction is open
/// waits for that transaction: the takeover's session (a store on a connection
/// of its own) is seen waiting for a lock, the guarded write commits first,
/// then the takeover gets the next generation and the old fence is rejected.
pub(super) async fn assert_takeover_waits_for_open_guarded_transaction(
    database: &TestDatabase,
    db: &DatabaseConnection,
) {
    reset(db).await;
    let store = races_store(db).await;
    let (contender_db, session) = contender_connection(database).await;
    let contender_store = races_store(&contender_db).await;
    let now = start();
    acquire(&store, "node-a", now - chrono::Duration::seconds(60), 1).await;
    let leader_a = fence("node-a", 1);
    let locked = Notify::new();
    let release_holder = Notify::new();

    let holder = with_transaction(db, async |txn| {
        let _fenced = store.store.check_fence_in(txn, &leader_a).await?;
        locked.notify_one();
        release_holder.notified().await;
        txn.execute_sql("INSERT INTO guarded_writes (id) VALUES (1)")
            .await
            .map_err(DbError::from)?;
        Ok::<_, RuntimeLeaseFenceError>(())
    });
    let contender = async {
        locked.notified().await;
        let takeover = acquire(&contender_store, "node-b", start(), 30);
        tokio::pin!(takeover);
        wait_for_lock_waiter(
            db,
            &[session],
            &mut takeover,
            "the takeover waits for the open guarded transaction",
        )
        .await;
        release_holder.notify_one();
        takeover.await
    };
    let (holder, takeover) = tokio::time::timeout(COORDINATION_TIMEOUT, async {
        tokio::join!(holder, contender)
    })
    .await
    .expect("coordinated takeover should finish");

    holder.expect("the guarded write commits before the takeover");
    assert_eq!(takeover, acquired_by("node-b", 2, start(), 30));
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
/// Released, the takeover's compare-and-set waits for that transaction's row lock (its session,
/// on a connection of its own, seen waiting, and not finished), so the guarded write commits first; then the
/// takeover lands on generation 2, the old fence is refused and the new owner is the current
/// holder. Without the lock in `check_fence_in` the takeover finishes while the guarded
/// transaction is open, and this fails.
pub(super) async fn assert_a_takeover_that_read_first_waits_for_the_guarded_transaction(
    database: &TestDatabase,
    db: &DatabaseConnection,
) {
    use aster_forge_db::testing::interleave::Scenario;

    reset(db).await;
    let store = races_store(db).await;
    let (contender_db, session) = contender_connection(database).await;
    let claimant = races_store(&contender_db).await;
    let start = utc("2026-06-01T12:00:00Z");
    assert_eq!(
        acquire(&store, "node-a", start, 1).await,
        acquired_by("node-a", 1, start, 1)
    );
    let later = start + chrono::Duration::seconds(5);
    let leader_a = fence("node-a", 1);

    let scenario = Scenario::new();
    let after_read = scenario
        .arm("runtime_lease_acquire.after_read")
        .expect("arm");
    // Joined in a task of its own, so the probe can poll it as the contender.
    let mut takeover = tokio::spawn(
        scenario
            .spawn("takeover", async move {
                acquire(&claimant, "node-b", later, 30).await
            })
            .join(),
    );
    let paused = after_read.reached().await.expect("the takeover has read");

    let locked = Notify::new();
    let release_holder = Notify::new();
    let guarded = with_transaction(db, async |txn| {
        let _fenced = store.store.check_fence_in(txn, &leader_a).await?;
        locked.notify_one();
        release_holder.notified().await;
        txn.execute_sql("INSERT INTO guarded_writes (id) VALUES (1)")
            .await
            .map_err(DbError::from)?;
        Ok::<_, RuntimeLeaseFenceError>(())
    });
    let contender = async {
        locked.notified().await;
        paused.release();
        wait_for_lock_waiter(
            db,
            &[session],
            &mut takeover,
            "the takeover waits for the guarded transaction it read before",
        )
        .await;
        release_holder.notify_one();
    };
    let (guarded, ()) = tokio::time::timeout(COORDINATION_TIMEOUT, async {
        tokio::join!(guarded, contender)
    })
    .await
    .expect("coordinated takeover should finish");

    guarded.expect("the guarded write commits before the takeover");
    assert_eq!(
        takeover
            .await
            .expect("takeover task")
            .expect("takeover joins"),
        acquired_by("node-b", 2, later, 30)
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
        holder_at(db, &LEASE_ID, later).await,
        Some(RuntimeLeaseOwner {
            lease_id: LEASE_ID,
            owner_id: owner("node-b"),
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
        acquired_by("node-a", 1, start, 30)
    );
    let locked = Notify::new();
    let release_holder = Notify::new();
    let guarded = with_transaction(db, async |txn| {
        let _fenced = store.store.check_fence_in(txn, &fence("node-a", 1)).await?;
        locked.notify_one();
        release_holder.notified().await;
        Ok::<_, RuntimeLeaseFenceError>(())
    });
    let reader = async {
        locked.notified().await;
        let read =
            tokio::time::timeout(Duration::from_secs(5), reading.current_holder(&LEASE_ID)).await;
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
            lease_id: LEASE_ID,
            owner_id: owner("node-a"),
            generation: 1,
            expires_at: start + chrono::Duration::seconds(30),
        })
    );
}

/// A standby's attempt is a plain read (#449): while the leader's guarded transaction holds the
/// lease row, it answers without waiting for that lock, where an insert or a conditional update
/// waits on `MySQL`. The leader's transaction ends only after the attempt returned or timed out.
pub(super) async fn assert_a_standby_does_not_wait_for_the_fence_lock(db: &DatabaseConnection) {
    reset(db).await;
    let store = races_store(db).await;
    let now = start();
    assert_eq!(
        acquire(&store, "node-a", now, TTL_SECS).await,
        acquired_by("node-a", 1, now, TTL_SECS)
    );
    let attempt = with_transaction(db, async |txn| {
        let _fenced = store.store.check_fence_in(txn, &fence("node-a", 1)).await?;
        Ok::<_, RuntimeLeaseFenceError>(
            tokio::time::timeout(
                Duration::from_secs(5),
                acquire(&store, "node-b", now, TTL_SECS),
            )
            .await,
        )
    })
    .await
    .expect("the guarded transaction commits");
    assert_eq!(
        attempt.expect("a standby does not wait for the fence's row lock"),
        standby("node-a", 1, claimed_until(now))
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
    db.execute_sql("CREATE SCHEMA IF NOT EXISTS app")
        .await
        .expect("app schema");
    let preflight = |db: DatabaseConnection| async move {
        let result = SchemaPreflight::new(
            &db,
            aster_forge_db::clock::Clock::new(std::sync::Arc::new(
                aster_forge_utils::time::SystemClock,
            )),
        )
        .require::<RuntimeLeaseDbStore>()
        .run()
        .await
        .map(|_| ());
        db.close().await.expect("close");
        result
    };

    // current_schema() is `app`, but the table lives in `public`.
    db.execute_sql(&set_search_path("app, public"))
        .await
        .expect("search_path");
    preflight(sea_orm::Database::connect(url).await.expect("pool"))
        .await
        .expect("the table is found through the search_path");

    // Not on the search_path at all: the lease SQL could not see it either.
    db.execute_sql(&set_search_path("app"))
        .await
        .expect("search_path");
    let error = preflight(sea_orm::Database::connect(url).await.expect("pool"))
        .await
        .expect_err("table not resolvable");
    let SchemaPreflightError::Check(SchemaCheckError::SchemaOutdated(outdated)) = error else {
        panic!("expected a schema gap, got {error:?}");
    };
    assert_eq!(outdated.gaps(), [SchemaGap::Table(TABLE)]);
    db.execute_sql(
        "DO $$ BEGIN EXECUTE format('ALTER DATABASE %I RESET search_path', current_database()); \
         END $$",
    )
    .await
    .expect("reset search_path");
}
