//! Takes of several windows against each other, against `clear_in`, and against the upkeep:
//! everything locks slot rows in key order, so they queue (or the upkeep skips) and no one
//! deadlocks.

use super::*;

/// One a minute and two an hour.
fn limits() -> Allowance {
    allowance(&[(1, 60), (2, 3600)])
}

/// One take of [`limits`] for addresses `a` and `b`, in that order, on `db`, then closes it.
async fn take_two(
    db: DatabaseConnection,
    store: CooldownStore,
    a: &'static str,
    b: &'static str,
) -> Outcome<AllowanceDecision> {
    let (a, b) = (address(a), address(b));
    let subjects = [CooldownSubject::Address(&a), CooldownSubject::Address(&b)];
    let decision = take_holding(&db, &store, None, &RESET, &subjects, &limits()).await;
    db.close().await.expect("close");
    decision
}

/// Two takes of two windows over the same two addresses, listed in opposite orders, queue: the
/// first pauses after locking its first slot row, the second then waits for that same row, as
/// both lock slot rows in key order (digest, period, slot).
pub(super) async fn multi_window_takes_in_opposite_orders_queue(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let mut connections = independent_connections(&database, 2).await;
    let scenario = Scenario::new();
    let locked = scenario.arm("verification_cooldowns.locked").expect("arm");
    let first = scenario.spawn(
        "first",
        take_two(
            connections.remove(0),
            store.clone(),
            "a@example.com",
            "b@example.com",
        ),
    );
    let first_holds = locked
        .reached()
        .await
        .expect("the first holds its first slot");
    // The first's five other slots and the second's six go through.
    locked.pass(11);
    let second_db = connections.remove(0);
    let session = Session::of(&second_db).await.unwrap();
    let second = scenario.spawn(
        "second",
        take_two(second_db, store.clone(), "b@example.com", "a@example.com"),
    );
    let mut second = tokio::spawn(second.join());
    if let Some(session) = session {
        wait_for_lock_waiter(&db, &[session], &mut second, "second waits").await;
    }
    first_holds.release();
    assert_eq!(
        first.join().await.expect("first").expect("no deadlock"),
        AllowanceDecision::Taken
    );
    assert_eq!(
        second.await.unwrap().expect("second").expect("no deadlock"),
        cooling(60)
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// `clear_in` and a take over the same two addresses (`PostgreSQL` and `MySQL`): the clear has
/// read the slot rows (paused); the take then locks its first slot row (paused); the clear,
/// listing the addresses the other way, locks in key order too, so it waits for that row rather
/// than locking the others first. Released, the take finishes, then the clear deletes every slot
/// row: neither fails with a deadlock.
#[cfg(feature = "database-container-tests")]
pub(super) async fn clearing_and_taking_the_same_addresses_queue(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let (a, b) = (address("a@example.com"), address("b@example.com"));
    let both = [CooldownSubject::Address(&a), CooldownSubject::Address(&b)];
    assert_eq!(
        take(&db, &store, &RESET, &both, &limits()).await,
        AllowanceDecision::Taken
    );
    clock.set(T0 + 60);
    let mut connections = independent_connections(&database, 2).await;
    let scenario = Scenario::new();
    let read = scenario
        .arm("verification_cooldowns.clear_read")
        .expect("arm");
    let locked = scenario.arm("verification_cooldowns.locked").expect("arm");

    let clear_db = connections.remove(0);
    let clear_session = Session::of(&clear_db).await.unwrap().expect("not SQLite");
    let clear_store = store.clone();
    let clearing = scenario.spawn("clear", async move {
        let (a, b) = (address("a@example.com"), address("b@example.com"));
        let subjects = [CooldownSubject::Address(&b), CooldownSubject::Address(&a)];
        let cleared = with_transaction(&AuthConnection::new(&clear_db), async |auth| {
            let cooling = auth.advance::<Cooldown>();
            clear_store.clear_in(&cooling, &RESET, &subjects).await
        })
        .await;
        clear_db.close().await.expect("close");
        cleared
    });
    let clear_read = read.reached().await.expect("the clear read the rows");
    let taking = scenario.spawn(
        "take",
        take_two(
            connections.remove(0),
            store.clone(),
            "a@example.com",
            "b@example.com",
        ),
    );
    let take_holds = locked
        .reached()
        .await
        .expect("the take holds its first slot");
    locked.pass(5);
    clear_read.release();
    let mut clearing = tokio::spawn(clearing.join());
    wait_for_lock_waiter(&db, &[clear_session], &mut clearing, "the clear waits").await;
    take_holds.release();
    assert_eq!(
        taking.join().await.expect("take").expect("no deadlock"),
        AllowanceDecision::Taken
    );
    assert_eq!(
        clearing
            .await
            .expect("task")
            .expect("clear")
            .expect("no deadlock"),
        6,
        "every slot row of both addresses"
    );
    for subject in both {
        assert_eq!(
            store.slots(&RESET, subject).await.expect("slots"),
            [],
            "cleared after the take"
        );
    }
    db.close().await.expect("close");
    database.cleanup().await;
}

/// The upkeep alongside a take (`PostgreSQL` and `MySQL`): the take holds its first slot row
/// (paused) and wants the rest. The upkeep, run meanwhile, waits for no one: it skips the held
/// row (left for the next run), deletes the other free rows and commits while the take is still
/// paused. Released, the take ensures the rows it still needs again and is taken: no deadlock.
#[cfg(feature = "database-container-tests")]
pub(super) async fn the_upkeep_skips_what_a_take_holds(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let (a, b) = (address("a@example.com"), address("b@example.com"));
    let both = [CooldownSubject::Address(&a), CooldownSubject::Address(&b)];
    assert_eq!(
        take(&db, &store, &RESET, &both, &limits()).await,
        AllowanceDecision::Taken
    );
    // Free by now: both minute slots and both hour placeholders.
    clock.set(T0 + 60);
    let mut connections = independent_connections(&database, 1).await;
    let scenario = Scenario::new();
    let locked = scenario.arm("verification_cooldowns.locked").expect("arm");
    let taking = scenario.spawn(
        "take",
        take_two(
            connections.remove(0),
            store.clone(),
            "a@example.com",
            "b@example.com",
        ),
    );
    let take_holds = locked
        .reached()
        .await
        .expect("the take holds its first slot");
    locked.pass(5);
    let deleted = tokio::time::timeout(
        Duration::from_secs(30),
        store.delete_expired(NonZeroU32::new(100).expect("limit")),
    )
    .await
    .expect("the upkeep does not wait for the take")
    .expect("no deadlock");
    assert_eq!(deleted, 3, "the held slot row is left for the next run");
    take_holds.release();
    assert_eq!(
        taking.join().await.expect("take").expect("no deadlock"),
        AllowanceDecision::Taken
    );
    db.close().await.expect("close");
    database.cleanup().await;
}
