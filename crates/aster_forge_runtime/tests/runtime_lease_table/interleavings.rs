//! Pause-point interleavings of the lease writes, on every backend (#240).
//!
//! Each test stops a claimant at a pause point in the store (`runtime_lease_acquire.after_insert`
//! or `runtime_lease_acquire.after_read`), runs the other side in a scripted order and asserts that
//! order's outcome. No test spawns contenders and hopes the scheduler interleaves them: a
//! contender that reads generation `n` and one that reads after another's write are separate,
//! named orders. The races only the database can order (compare-and-sets queued behind one row
//! lock) are in `races` (`PostgreSQL` and `MySQL`).

#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    reason = "test code: a panic fails the test"
)]

use super::*;
use aster_forge_db::testing::interleave::{PausePoint, Paused, Scenario, ScenarioTask};

/// The step between an acquisition's read of an existing row and its compare-and-set.
pub(super) const AFTER_READ: &str = "runtime_lease_acquire.after_read";

/// An acquisition stopped at [`AFTER_READ`]: it has read the row and decided nothing yet.
pub(super) struct Claimant {
    task: ScenarioTask<RuntimeLeaseAcquire>,
    paused: Paused,
}

impl Claimant {
    /// Starts `owner_id`'s acquisition at `at` on `store` as the scenario task `label`, and waits
    /// until it stops after its read. Start claimants one at a time, so each read happens in the
    /// order the test starts them.
    pub(super) async fn read(
        scenario: &Scenario,
        after_read: &PausePoint,
        store: &Leases,
        label: &str,
        owner_id: &'static str,
        at: DateTime<Utc>,
    ) -> Self {
        let claimant = store.clone();
        let task = scenario.spawn(label, async move {
            acquire(&claimant, owner_id, at, TTL_SECS).await
        });
        let paused = after_read.reached().await.expect("the claimant has read");
        assert_eq!(paused.task(), label, "the claimant just started stopped");
        Self { task, paused }
    }

    /// Lets the claimant run its compare-and-set, without waiting for it.
    pub(super) fn resume(self) -> ScenarioTask<RuntimeLeaseAcquire> {
        self.paused.release();
        self.task
    }

    /// Lets the claimant run its compare-and-set and returns its outcome.
    pub(super) async fn finish(self) -> RuntimeLeaseAcquire {
        self.resume().join().await.expect("claimant task")
    }
}

/// The TTL every claimant asks for.
pub(super) const TTL_SECS: u64 = 30;

/// The expiry a claimant writes when it acquires at `at`.
pub(super) fn claimed_until(at: DateTime<Utc>) -> DateTime<Utc> {
    at + chrono::Duration::from_std(std::time::Duration::from_secs(TTL_SECS)).expect("a small TTL")
}

/// A standby outcome naming `holder` at `generation`, expiring at `expires_at`.
pub(super) fn standby(
    holder: &str,
    generation: i64,
    expires_at: DateTime<Utc>,
) -> RuntimeLeaseAcquire {
    RuntimeLeaseAcquire::Standby {
        owner: Some(RuntimeLeaseOwner {
            owner_id: owner(holder).to_string(),
            generation,
            expires_at,
        }),
    }
}

/// The stored owner, generation and expiry of the lease row.
pub(super) async fn held(db: &DatabaseConnection) -> (String, i64, DateTime<Utc>) {
    let row = stored_lease(db).await;
    (row.owner_id, row.generation, row.expires_at)
}

/// What [`held`] reads when `holder` holds `generation` until `expires_at`.
pub(super) fn holding(
    holder: &str,
    generation: i64,
    expires_at: DateTime<Utc>,
) -> (String, i64, DateTime<Utc>) {
    (owner(holder).to_string(), generation, expires_at)
}

/// Deletes the lease row between the orders of one test.
async fn clear_leases(db: &DatabaseConnection) {
    db.execute_sql("DELETE FROM aster_forge_runtime_leases")
        .await
        .expect("clear leases");
}

/// A lease `holder` acquired a minute before [`start`] for one second: expired and untaken.
async fn expired_lease(store: &Leases, holder: &str) {
    assert_eq!(
        acquire(store, holder, start() - chrono::Duration::seconds(60), 1).await,
        RuntimeLeaseAcquire::Acquired { generation: 1 }
    );
}

// --- First acquisition --------------------------------------------------------------------------

/// Two claimants of a lease nobody has held: the second acquires between the first's read (no
/// row) and its insert (`runtime_lease_acquire.before_insert`). The first's insert fails on the
/// taken key, and it stands by with the second as holder.
pub(super) async fn first_acquisitions_racing_have_one_winner(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = migrated(&db).await;
    let now = start();
    let scenario = Scenario::new();
    let before_insert = scenario
        .arm("runtime_lease_acquire.before_insert")
        .expect("arm");
    let claimant = store.clone();
    let first = scenario.spawn("first", async move {
        acquire(&claimant, "node-a", now, TTL_SECS).await
    });
    let paused = before_insert.reached().await.expect("no row was read");
    // Not a scenario task, so the armed point does not stop it.
    assert_eq!(
        acquire(&store, "node-b", now, TTL_SECS).await,
        RuntimeLeaseAcquire::Acquired { generation: 1 }
    );
    paused.release();
    assert_eq!(
        first.join().await.expect("claimant task"),
        standby("node-b", 1, claimed_until(now))
    );
    assert_eq!(held(&db).await, holding("node-b", 1, claimed_until(now)));
    db.close().await.expect("close");
    database.cleanup().await;
}

// --- Takeover and reacquisition -----------------------------------------------------------------

/// Three claimants read the same expired row (generation 1) before any of them writes, and are
/// released one at a time, in three orders. In each order the first released lands on generation
/// 2; every later one finds its compare-and-set on generation 1 matching nothing and stands by
/// with the first as holder; the row holds the first's owner, generation and expiry.
pub(super) async fn takeover_contenders_reading_one_generation_have_one_winner(backend: Backend) {
    const CONTENDERS: [&str; 3] = ["node-b", "node-c", "node-d"];
    let (database, db) = backend.open().await;
    let store = migrated(&db).await;
    let now = start();
    for order in [[0, 1, 2], [1, 2, 0], [2, 0, 1]] {
        clear_leases(&db).await;
        expired_lease(&store, "node-old").await;
        let scenario = Scenario::new();
        let after_read = scenario.arm(AFTER_READ).expect("arm");
        let mut claimants = Vec::new();
        for name in CONTENDERS {
            claimants.push(Some(
                Claimant::read(&scenario, &after_read, &store, name, name, now).await,
            ));
        }
        let winner = CONTENDERS[order[0]];
        for (position, index) in order.into_iter().enumerate() {
            let claimant = claimants[index]
                .take()
                .expect("each claimant is released once");
            let expected = if position == 0 {
                RuntimeLeaseAcquire::Acquired { generation: 2 }
            } else {
                standby(winner, 2, claimed_until(now))
            };
            assert_eq!(
                claimant.finish().await,
                expected,
                "{} released at position {position} of {order:?}",
                CONTENDERS[index]
            );
        }
        assert_eq!(held(&db).await, holding(winner, 2, claimed_until(now)));
    }
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Reacquisitions by the holder itself: `owner_or_expired` holds for every one of them, so only
/// the generation compare-and-set separates them. The first and the second read generation 1;
/// the first writes generation 2; only then does the third read (generation 2). The second's
/// compare-and-set on generation 1 matches nothing, so it stands by with generation 2 as the
/// holder's, and the third lands on generation 3: no generation is handed out twice. The
/// superseded fences (generations 1 and 2, the same owner) then neither renew, release nor pass
/// the fence check, and the current one does.
pub(super) async fn same_owner_reacquisitions_hand_out_each_generation_once(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = migrated(&db).await;
    let now = start();
    assert_eq!(
        acquire(&store, "node-a", now, 30).await,
        RuntimeLeaseAcquire::Acquired { generation: 1 }
    );
    let scenario = Scenario::new();
    let after_read = scenario.arm(AFTER_READ).expect("arm");
    let first = Claimant::read(&scenario, &after_read, &store, "first", "node-a", now).await;
    let second = Claimant::read(&scenario, &after_read, &store, "second", "node-a", now).await;
    assert_eq!(
        first.finish().await,
        RuntimeLeaseAcquire::Acquired { generation: 2 }
    );
    let later = now + chrono::Duration::seconds(1);
    let third = Claimant::read(&scenario, &after_read, &store, "third", "node-a", later).await;
    assert_eq!(
        second.finish().await,
        standby("node-a", 2, claimed_until(now)),
        "the second read generation 1, which the first replaced"
    );
    assert_eq!(
        third.finish().await,
        RuntimeLeaseAcquire::Acquired { generation: 3 },
        "the third read generation 2"
    );
    assert_eq!(held(&db).await, holding("node-a", 3, claimed_until(later)));

    for stale in [1, 2] {
        let stale_fence = fence("node-a", stale);
        assert_eq!(
            store
                .renew(&stale_fence, later, later + chrono::Duration::seconds(60))
                .await
                .expect("renew"),
            FencedWrite::Fenced,
            "generation {stale} does not renew generation 3"
        );
        store.release(&stale_fence, later).await.expect("release");
        assert!(
            matches!(
                guarded_write(&store, &db, &stale_fence, stale).await,
                Err(RuntimeLeaseFenceError::Superseded { held: refused, current: Some(3) })
                    if refused == stale
            ),
            "generation {stale} does not pass the fence check"
        );
    }
    assert_eq!(
        held(&db).await,
        holding("node-a", 3, claimed_until(later)),
        "the superseded fences changed nothing"
    );
    guarded_write(&store, &db, &fence("node-a", 3), 3)
        .await
        .expect("the current fence passes");
    assert_eq!(guarded_rows(&db).await, vec![3]);
    db.close().await.expect("close");
    database.cleanup().await;
}

// --- Takeover against renewal and release -------------------------------------------------------

/// A takeover against the holder's renewal of its expired, untaken lease, both orders after the
/// takeover's read (generation 1, expired):
///
/// - the renewal lands before the takeover's compare-and-set: the renewed expiry no longer
///   matches `expires_at <= now`, so the takeover stands by with the renewed lease and the row
///   keeps generation 1 and the renewed expiry;
/// - the takeover's compare-and-set lands first: it takes generation 2, and the renewal finds
///   its fence superseded.
pub(super) async fn a_renewal_and_a_takeover_exclude_each_other(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = migrated(&db).await;
    let now = start();
    let renewed_until = now + chrono::Duration::seconds(45);

    expired_lease(&store, "node-a").await;
    let scenario = Scenario::new();
    let after_read = scenario.arm(AFTER_READ).expect("arm");
    let takeover = Claimant::read(&scenario, &after_read, &store, "takeover", "node-b", now).await;
    assert_eq!(
        store
            .renew(&fence("node-a", 1), now, renewed_until)
            .await
            .expect("renew"),
        FencedWrite::Applied,
        "the holder renews its expired, untaken lease"
    );
    assert_eq!(
        takeover.finish().await,
        standby("node-a", 1, renewed_until),
        "the takeover read an expired lease, but the renewed one is not taken over"
    );
    assert_eq!(held(&db).await, holding("node-a", 1, renewed_until));

    clear_leases(&db).await;
    expired_lease(&store, "node-a").await;
    let takeover = Claimant::read(
        &scenario,
        &after_read,
        &store,
        "takeover-first",
        "node-b",
        now,
    )
    .await;
    assert_eq!(
        takeover.finish().await,
        RuntimeLeaseAcquire::Acquired { generation: 2 }
    );
    assert_eq!(
        store
            .renew(&fence("node-a", 1), now, renewed_until)
            .await
            .expect("renew"),
        FencedWrite::Fenced,
        "the renewal after the takeover finds its fence superseded"
    );
    assert_eq!(held(&db).await, holding("node-b", 2, claimed_until(now)));
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A takeover against the holder's release, in the orders around the takeover's read:
///
/// - the release lands between the takeover's read of the expired lease and its compare-and-set:
///   the release keeps the generation, so the takeover still lands on generation 2;
/// - the old holder's release arrives after the takeover: its fence matches nothing, and the
///   new holder keeps the lease;
/// - the claimant read the live lease, and the holder releases before the claimant resumes: the
///   claimant stands by on what it read and writes nothing; the row stays released, and the
///   claimant's next attempt acquires generation 2.
pub(super) async fn a_release_and_a_takeover_in_every_order(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = migrated(&db).await;
    let now = start();
    let scenario = Scenario::new();
    let after_read = scenario.arm(AFTER_READ).expect("arm");

    expired_lease(&store, "node-a").await;
    let takeover = Claimant::read(&scenario, &after_read, &store, "takeover", "node-b", now).await;
    store
        .release(&fence("node-a", 1), now)
        .await
        .expect("release");
    assert_eq!(
        takeover.finish().await,
        RuntimeLeaseAcquire::Acquired { generation: 2 },
        "a release between the read and the write keeps the generation the takeover read"
    );
    assert_eq!(held(&db).await, holding("node-b", 2, claimed_until(now)));
    store
        .release(&fence("node-a", 1), now)
        .await
        .expect("release");
    assert_eq!(
        held(&db).await,
        holding("node-b", 2, claimed_until(now)),
        "the old holder's late release does not release the new holder"
    );

    clear_leases(&db).await;
    assert_eq!(
        acquire(&store, "node-a", now, 30).await,
        RuntimeLeaseAcquire::Acquired { generation: 1 }
    );
    let claimant = Claimant::read(&scenario, &after_read, &store, "claimant", "node-b", now).await;
    store
        .release(&fence("node-a", 1), now)
        .await
        .expect("release");
    assert_eq!(
        claimant.finish().await,
        standby("node-a", 1, claimed_until(now)),
        "the claimant decides on the live lease it read"
    );
    assert_eq!(
        held(&db).await,
        holding("node-a", 1, DateTime::UNIX_EPOCH),
        "the standby wrote nothing"
    );
    assert_eq!(
        acquire(&store, "node-b", now, 30).await,
        RuntimeLeaseAcquire::Acquired { generation: 2 }
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A guarded write that runs entirely between a takeover's read of the expired lease and its
/// compare-and-set: the untaken lease's fence still passes, so the write commits, and the
/// takeover then lands on generation 2 and supersedes the old fence. (With the guarded
/// transaction still open at the compare-and-set, the takeover waits for its row lock: `races`,
/// on `PostgreSQL` and `MySQL`.)
pub(super) async fn a_guarded_write_between_a_takeovers_read_and_write_commits_first(
    backend: Backend,
) {
    let (database, db) = backend.open().await;
    let store = migrated(&db).await;
    let now = start();
    expired_lease(&store, "node-a").await;
    let scenario = Scenario::new();
    let after_read = scenario.arm(AFTER_READ).expect("arm");
    let takeover = Claimant::read(&scenario, &after_read, &store, "takeover", "node-b", now).await;
    guarded_write(&store, &db, &fence("node-a", 1), 1)
        .await
        .expect("the expired, untaken lease still fences the old holder's write");
    assert_eq!(
        takeover.finish().await,
        RuntimeLeaseAcquire::Acquired { generation: 2 }
    );
    assert!(matches!(
        guarded_write(&store, &db, &fence("node-a", 1), 2)
            .await
            .expect_err("superseded"),
        RuntimeLeaseFenceError::Superseded {
            held: 1,
            current: Some(2)
        }
    ));
    assert_eq!(guarded_rows(&db).await, vec![1]);
    db.close().await.expect("close");
    database.cleanup().await;
}

// --- The insert and owner comparison --------------------------------------------------------------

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

/// A failure after the insert cannot fail the first acquisition or skip a generation (#211).
/// The acquisition is paused right after its insert (`runtime_lease_acquire.after_insert`) while
/// another connection locks every reader out of the table: from then on, any statement on the
/// store's connection fails with a retryable lock timeout, the failure that
/// `ActiveModel::insert`'s read-back (on `MySQL`) turned into a takeover of the claimant's own
/// row under generation 2, or into an error while holding the lease. The acquisition still
/// returns generation 1, exactly one row exists, and it holds generation 1 for that owner.
pub(super) async fn a_failure_after_the_insert_cannot_fail_the_acquisition(backend: Backend) {
    let (database, db) = backend.open().await;
    migrate_runtime(
        &db,
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("migrate");
    // The store gets one connection whose lock waits end quickly, the locker another.
    let store_db = second_connection(&database).await;
    aster_forge_db::testing::lock_wait::short_lock_waits(&store_db)
        .await
        .expect("short lock waits");
    let store = store_on(&store_db).await;
    let locker = second_connection(&database).await;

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
            // `MySQL`'s `LOCK TABLES` is outside the prepared-statement protocol.
            .execute_unprepared_sql(statement, None)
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
        .try_acquire_lease(&OTHER_LEASE_ID, &owner("node-b"), now, 30)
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
    locker
        .execute_unprepared_sql(unlock, None)
        .await
        .expect("unlock");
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
    assert_eq!(count_rows(&db, TABLE).await, 1, "exactly one row");
    let row = stored_lease(&db).await;
    assert_eq!(
        (row.owner_id.as_str(), row.generation),
        (owner("node-a").as_str(), 1),
        "the returned fence is the stored one"
    );
    assert_fence_current(&store, &db, &fence("node-a", 1)).await;
    locker.close().await.expect("close");
    store_db.close().await.expect("close");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Owner ids compare byte for byte on every backend. A runtime id is lowercase, but a stored
/// owner may not be: a row imported from the legacy table keeps the id it had. The holder's row
/// here carries `node-a`'s id in upper case; the claimant `node-a` reads it expired and pauses
/// before its compare-and-set (`runtime_lease_acquire.after_read`), and the holder renews
/// meanwhile. The takeover then matches neither the owner (another id) nor expiry, so it does
/// not happen: under a case-insensitive `owner_id` (`MySQL`'s default collation) it took the
/// renewed lease over. `node-a`'s fence never renews or releases the holder's lease either.
pub(super) async fn owner_ids_differing_in_case_are_different_owners(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = migrated(&db).await;
    let start = utc("2026-06-01T12:00:00Z");
    assert_eq!(
        acquire(&store, "node-a", start, 1).await,
        RuntimeLeaseAcquire::Acquired { generation: 1 }
    );
    let holder = owner("node-a").as_str().to_uppercase();
    update_lease(&db, "owner_id", sea_orm::Value::from(holder.clone())).await;
    let later = start + chrono::Duration::seconds(5);

    let scenario = Scenario::new();
    let after_read = scenario.arm(AFTER_READ).expect("arm");
    let claimant = store.clone();
    let takeover = scenario.spawn("takeover", async move {
        acquire(&claimant, "node-a", later, 30).await
    });
    let paused = after_read.reached().await.expect("paused after the read");
    // The holder renews its expired, untaken lease.
    update_lease(
        &db,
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

    assert_eq!(
        store
            .renew(
                &fence("node-a", 1),
                later,
                later + chrono::Duration::seconds(60)
            )
            .await
            .expect("renew"),
        FencedWrite::Fenced,
        "another owner's fence does not renew"
    );
    store
        .release(&fence("node-a", 1), later)
        .await
        .expect("release");
    let row = stored_lease(&db).await;
    assert_eq!(
        (row.owner_id.as_str(), row.generation, row.expires_at),
        (holder.as_str(), 1, later + chrono::Duration::seconds(30)),
        "another owner's fence does not release"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Sets `column` of the one lease row to `value` outside the store, as data an older release
/// wrote.
async fn update_lease(db: &DatabaseConnection, column: &str, value: sea_orm::Value) {
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture: writes the one lease row as data an older release wrote"
    )]
    let update = Query::update()
        .table(Alias::new(TABLE))
        .value(Alias::new(column), value)
        .to_owned();
    db.execute(&update).await.expect("update the lease row");
}

/// The returned fence passes the fence check in a fresh transaction.
async fn assert_fence_current(store: &Leases, db: &DatabaseConnection, fence: &RuntimeLeaseFence) {
    with_transaction(db, async |txn| {
        store
            .store
            .check_fence_in(txn, fence)
            .await
            .map(|_fenced| ())
    })
    .await
    .expect("the returned fence is current");
}
