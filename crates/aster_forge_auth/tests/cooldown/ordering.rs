//! Concurrent and overlapping starts, lock order and the clock read after the lock.

use super::*;

/// Eight starts for one address, each on its own connection after a barrier: exactly one
/// starts, the others refuse, and none fails (on `SQLite` they wait for the write lock).
pub(super) async fn concurrent_starts_have_one_winner(backend: Backend) {
    let database = backend.database().await;
    let db = database.connect().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let barrier = Arc::new(tokio::sync::Barrier::new(8));
    let tasks: Vec<_> = independent_connections(&database, 8)
        .await
        .into_iter()
        .map(|db| {
            let (store, barrier) = (store.clone(), barrier.clone());
            tokio::spawn(async move {
                barrier.wait().await;
                let alice = address("alice@example.com");
                let decision = start_holding(
                    &db,
                    &store,
                    None,
                    &RESET,
                    &[CooldownSubject::Address(&alice)],
                    period(60),
                )
                .await;
                db.close().await.expect("close");
                decision
            })
        })
        .collect();
    let mut started = 0;
    for task in tasks {
        let decision = task.await.expect("task").expect("no contender fails");
        if decision == CooldownDecision::Started {
            started += 1;
        } else {
            assert_eq!(decision, cooling(60));
        }
    }
    assert_eq!(started, 1, "exactly one start");
    assert_eq!(row_count(&db).await, 1);
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Two starts of the same two subjects, listed in opposite orders, queue instead of
/// deadlocking: the first pauses after locking its first row, the second (listed the other way)
/// then waits for that same row, because both lock in digest order. Without the order the
/// second would lock the other row first, and the first would deadlock on it once released.
pub(super) async fn overlapping_starts_in_opposite_orders_queue(backend: Backend) {
    let database = backend.database().await;
    let db = database.connect().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let mut connections = independent_connections(&database, 2).await;
    let scenario = Scenario::new();
    let locked = scenario.arm("verification_cooldowns.locked").expect("arm");

    let spawn = |label: &str, db: DatabaseConnection, reversed: bool| {
        let store = store.clone();
        scenario.spawn(label, async move {
            let a = address("a@example.com");
            let flow = flow(1);
            let mut subjects = vec![
                CooldownSubject::Address(&a),
                CooldownSubject::Subject(&flow),
            ];
            if reversed {
                subjects.reverse();
            }
            let decision = start_holding(&db, &store, None, &RESET, &subjects, period(60)).await;
            db.close().await.expect("close");
            decision
        })
    };
    let first = spawn("first", connections.remove(0), false);
    let first_holds = locked
        .reached()
        .await
        .expect("the first holds its first row");
    // The first's second row and both of the second's go through.
    locked.pass(3);
    let second_db = connections.remove(0);
    let session = Session::of(&second_db).await.unwrap();
    let mut second = tokio::spawn(spawn("second", second_db, true).join());
    if let Some(session) = session {
        wait_for_lock_waiter(&db, &[session], &mut second, "second waits").await;
    }
    first_holds.release();
    assert_eq!(
        first.join().await.expect("first").expect("no deadlock"),
        CooldownDecision::Started
    );
    assert_eq!(
        second.await.unwrap().expect("second").expect("no deadlock"),
        cooling(60)
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Two separate starts in one transaction on `db`: flow `first`'s cooldown, then flow `second`'s.
/// The digest order covers one call only, so these lock in call order.
async fn start_in_two_calls(
    db: DatabaseConnection,
    store: CooldownStore,
    first: u16,
    second: u16,
) -> Outcome<[CooldownDecision; 2]> {
    let (first, second) = (flow(first), flow(second));
    let decided = with_auth_transaction(&db, async |auth| {
        let cooling = auth.advance::<Cooldown>();
        let mut decisions = [CooldownDecision::Started; 2];
        for (decision, subject) in decisions.iter_mut().zip([&first, &second]) {
            *decision = store
                .try_start_in(
                    &cooling,
                    &RESET,
                    &[CooldownSubject::Subject(subject)],
                    period(60),
                )
                .await?;
        }
        Ok(decisions)
    })
    .await;
    db.close().await.expect("close");
    decided
}

/// The documented rule for separate starts in one transaction: when every transaction makes them
/// in the same order, they queue. The first transaction pauses holding flow 1's row (its first
/// call); the second, also starting with flow 1, waits for it (seen in the lock-wait view on
/// `PostgreSQL` and `MySQL`); both finish, and the second finds both cooldowns running.
pub(super) async fn separate_starts_in_one_order_queue(backend: Backend) {
    let database = backend.database().await;
    let db = database.connect().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let mut connections = independent_connections(&database, 2).await;
    let scenario = Scenario::new();
    let locked = scenario.arm("verification_cooldowns.locked").expect("arm");
    let first = scenario.spawn(
        "first",
        start_in_two_calls(connections.remove(0), store.clone(), 1, 2),
    );
    let first_holds = locked.reached().await.expect("the first holds flow 1");
    // The first's flow 2 and both of the second's rows go through.
    locked.pass(3);
    let second_db = connections.remove(0);
    let session = Session::of(&second_db).await.unwrap();
    let second = scenario.spawn("second", start_in_two_calls(second_db, store.clone(), 1, 2));
    let mut second = tokio::spawn(second.join());
    if let Some(session) = session {
        wait_for_lock_waiter(&db, &[session], &mut second, "second waits").await;
    }
    first_holds.release();
    assert_eq!(
        first.join().await.expect("first").expect("no deadlock"),
        [CooldownDecision::Started; 2]
    );
    assert_eq!(
        second.await.unwrap().expect("second").expect("no deadlock"),
        [cooling(60), cooling(60)]
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// The documented limit (`PostgreSQL` and `MySQL`): the digest order covers one call, so two
/// transactions that make separate starts over the same rows in opposite orders can deadlock.
/// The first holds flow 1 (paused), the second locks flow 2 and then waits for flow 1; released,
/// the first waits for flow 2. The database aborts exactly one: its start fails with
/// `CooldownStoreError::Database`, a retryable `Deadlock`, and the other finishes. `SQLite`
/// serializes write transactions (`BEGIN IMMEDIATE`) and cannot deadlock here.
#[cfg(feature = "database-container-tests")]
pub(super) async fn separate_starts_in_opposite_orders_can_deadlock(backend: Backend) {
    let database = backend.database().await;
    let db = database.connect().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let mut connections = independent_connections(&database, 2).await;
    let scenario = Scenario::new();
    let locked = scenario.arm("verification_cooldowns.locked").expect("arm");
    let first = scenario.spawn(
        "first",
        start_in_two_calls(connections.remove(0), store.clone(), 1, 2),
    );
    let first_holds = locked.reached().await.expect("the first holds flow 1");
    // The second's flow 2, and the survivor's last row, go through.
    locked.pass(3);
    let second_db = connections.remove(0);
    let session = Session::of(&second_db).await.unwrap().expect("not SQLite");
    let second = scenario.spawn("second", start_in_two_calls(second_db, store.clone(), 2, 1));
    let mut second = tokio::spawn(second.join());
    wait_for_lock_waiter(&db, &[session], &mut second, "second waits").await;
    first_holds.release();
    let outcomes = [
        first.join().await.expect("first"),
        second.await.expect("task").expect("second"),
    ];
    let deadlocked = outcomes
        .iter()
        .filter(|outcome| {
            matches!(outcome, Err(CooldownStoreError::Database(error))
                if error.database_error_kind() == Some(DatabaseErrorKind::Deadlock)
                    && error.is_retryable())
        })
        .count();
    assert_eq!(
        deadlocked, 1,
        "exactly one aborted as a deadlock: {outcomes:?}"
    );
    assert!(
        outcomes
            .iter()
            .any(|outcome| matches!(outcome, Ok(decisions) if *decisions == [CooldownDecision::Started; 2])),
        "the other finished: {outcomes:?}"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// D1 (`PostgreSQL` and `MySQL`): a start that waited for the row lock decides at the time after
/// the wait. Another transaction holds the row `FOR UPDATE`; the start waits for it, seen in the
/// lock-wait view. The clock reads `t0 + 30` (still cooling) while the lock is held and
/// `t0 + 67` once it is released (`LockAwareClock`): the start succeeds and its cooldown ends
/// 60 seconds after `t0 + 67`, and no read happened while the lock was held. `SQLite` has no row
/// lock to wait on: its write transactions begin `IMMEDIATE` (#255), so a transaction holds the
/// writer lock before any read and the clock read after the locks is structurally after every
/// other writer.
#[cfg(feature = "database-container-tests")]
pub(super) async fn the_clock_is_read_after_the_lock(backend: Backend) {
    let database = backend.database().await;
    let db = database.connect().await;
    let manual = ManualClock::at(T0);
    let store = ready_store(&db, manual.clone()).await;
    let alice = address("alice@example.com");
    assert_eq!(
        start(
            &db,
            &store,
            &RESET,
            &[CooldownSubject::Address(&alice)],
            period(60)
        )
        .await,
        CooldownDecision::Started
    );
    let mut connections = independent_connections(&database, 2).await;
    let waiter = connections.pop().expect("waiter");
    let holder = connections.pop().expect("holder");
    let holding = aster_forge_db::transaction::begin(&holder)
        .await
        .expect("begin");
    holding
        .execute_sql(&format!("SELECT purpose FROM {TABLE} FOR UPDATE"))
        .await
        .expect("lock the row");
    let clock = Arc::new(LockAwareClock::new(T0 + 30, T0 + 67));
    let task_store = ready_store(&db, clock.clone()).await;
    let session = Session::of(&waiter).await.unwrap().expect("not SQLite");
    let mut starting = tokio::spawn(async move {
        let alice = address("alice@example.com");
        let decision = start_holding(
            &waiter,
            &task_store,
            None,
            &RESET,
            &[CooldownSubject::Address(&alice)],
            period(60),
        )
        .await;
        waiter.close().await.expect("close");
        decision
    });
    wait_for_lock_waiter(&db, &[session], &mut starting, "start waits").await;
    clock.release();
    aster_forge_db::transaction::commit(holding)
        .await
        .expect("release the row");
    let decision = starting.await.expect("task").expect("start");
    assert_eq!(
        clock.reads_while_held(),
        0,
        "the clock is not read while the lock is held"
    );
    assert_eq!(
        decision,
        CooldownDecision::Started,
        "the clock is read after the lock wait"
    );
    manual.set(T0 + 67 + 59);
    assert_eq!(
        start(
            &db,
            &store,
            &RESET,
            &[CooldownSubject::Address(&alice)],
            period(60)
        )
        .await,
        cooling(1),
        "the cooldown runs from the time after the wait"
    );
    holder.close().await.expect("close");
    db.close().await.expect("close");
    database.cleanup().await;
}
