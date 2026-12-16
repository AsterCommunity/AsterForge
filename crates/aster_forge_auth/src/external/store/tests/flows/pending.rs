//! Pending flows: pools, browsers, expiry, its extension and clock reads.
#![expect(
    clippy::arithmetic_side_effects,
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use super::*;

/// Which flow [`consume_on`] consumes.
#[derive(Clone)]
enum Consumed {
    Login(StateHash),
    Pending(FlowHash),
}

/// Consumes `target` for `binding` on its own pool, then closes the pool; whether it got the flow.
async fn consume_on(
    db: DatabaseConnection,
    store: ExternalAuthFlowStore,
    target: Consumed,
    binding: BrowserBinding,
) -> Outcome<bool> {
    let consumed = match &target {
        Consumed::Login(state) => consume_login(&db, &store, state, &binding)
            .await
            .map(|flow| flow.is_some()),
        Consumed::Pending(flow) => consume_pending(&db, &store, flow, &binding)
            .await
            .map(|flow| flow.is_some()),
    };
    db.close().await.expect("close");
    consumed
}

/// Single consumption across independent pools (on `SQLite`, writer pools on the same file, as
/// product processes open it): the first consumer pauses holding the flow (on `SQLite`, the
/// writer lock its `BEGIN IMMEDIATE` took). On `PostgreSQL` and `MySQL` the second is seen waiting
/// in the lock-wait view. `SQLite` has no lock-wait view, so a consumer with `short_lock_waits`
/// shows where it contends: it fails with a lock timeout at its BEGIN, having never read the clock
/// (a deferred BEGIN would read the unconsumed row and the clock first, and fail only at its
/// write). Then, on every backend, a consumer with the normal busy timeout started while the first
/// holds the flow gets `None` once the first commits: no busy error and no second payload. Login
/// flows, then pending flows.
pub(super) async fn independent_pools_consume_once(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = SecondsClock::at(T0);
    let (_, store) = stores(&db, clock.clone()).await;
    let (state, binding) = (StateHash::of("two-pools"), browser());
    start(&db, &store, new_login(&state, &binding))
        .await
        .expect("start");
    let (flow, _) = pending_flow(&db, &store, "two-pools").await;
    for point in [
        "external_auth_login_flows.consume.locked",
        "external_auth_pending_flows.locked",
    ] {
        let mut pools = independent_connections(&database, 2).await;
        let (second_db, first_db) = (pools.pop().expect("one"), pools.pop().expect("two"));
        let target = if point == "external_auth_pending_flows.locked" {
            Consumed::Pending(flow.clone())
        } else {
            Consumed::Login(state.clone())
        };
        let consume = |db: DatabaseConnection, store: &ExternalAuthFlowStore| {
            consume_on(db, store.clone(), target.clone(), browser())
        };
        // The clock counts every read while the first holds the writer lock (never released
        // here), and the impatient pool gives up after its short busy timeout: no sleep, no race.
        let impatient_clock = Arc::new(LockAwareClock::new(T0, T0));
        let (_, impatient_store) = stores(&db, impatient_clock.clone()).await;
        let second_session = Session::of(&second_db).await.unwrap();
        let scenario = Scenario::new();
        let locked = scenario.arm(point).expect("arm");
        let first = scenario.spawn("first", consume(first_db, &store));
        let first_holds = locked.reached().await.expect("the first holds the flow");
        if backend == Backend::Sqlite {
            let impatient = independent_connections(&database, 1).await.pop().unwrap();
            short_lock_waits(&impatient).await.expect("short waits");
            assert_contends(consume(impatient, &impatient_store), |error| match error {
                ExternalAuthStoreError::Database(error) => Some(error),
                _ => None,
            })
            .await;
            assert_eq!(
                impatient_clock.reads_while_held(),
                0,
                "{point}: it contended at BEGIN, before reading the flow or the clock"
            );
        }
        let (connected, reached) = tokio::sync::oneshot::channel();
        let second_consumption = consume(second_db.clone(), &store);
        let mut second = tokio::spawn(async move {
            second_db.ping().await.expect("the second pool connects");
            connected.send(()).expect("signal");
            second_consumption.await
        });
        reached.await.expect("the second connected");
        if let Some(session) = second_session {
            wait_for_lock_waiter(&db, &[session], &mut second, "second waits").await;
        }
        first_holds.release();
        assert!(
            first.join().await.expect("first").expect("first consumes"),
            "{point}"
        );
        assert!(
            !second.await.expect("second").expect("no busy error"),
            "{point}: no second payload"
        );
    }
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A pending flow copies the login flow's provider, browser binding and return path; it is locked
/// and consumed only by that browser, once.
pub(super) async fn pending_flows_follow_their_browser(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = SecondsClock::at(T0);
    let (_, store) = stores(&db, clock.clone()).await;
    let (flow, created) = pending_flow(&db, &store, "pending-1").await;
    assert_eq!(created.binding, browser());
    assert_eq!(created.provider, GITHUB);
    assert_eq!(created.return_path, "/files");
    assert_eq!(created.expires_at, at(T0 + i64::from(PENDING_TTL)));
    assert_eq!(
        lock_pending(&db, &store, &flow, &browser()).await,
        Some(created.clone())
    );
    assert_eq!(
        lock_pending(&db, &store, &flow, &other_browser()).await,
        None
    );
    assert_eq!(
        consume_pending(&db, &store, &flow, &other_browser())
            .await
            .expect("other browser"),
        None,
        "another browser consumes nothing"
    );
    let consumed = consume_pending(&db, &store, &flow, &browser())
        .await
        .expect("consume")
        .expect("live");
    assert_eq!(consumed.namespace.as_str(), "https://github.com");
    assert_eq!(
        consumed.provider_email.as_deref(),
        Some("alice@example.com")
    );
    assert_eq!(
        consume_pending(&db, &store, &flow, &browser())
            .await
            .expect("again"),
        None
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A pending flow is live until one second before `expires_at` and dead at it; one microsecond
/// before it is live too, now that readings carry microseconds (#219), and a clock stepped back
/// an hour after the insert keeps it live (no wrap, no panic); eight concurrent consumptions of
/// a live one have exactly one winner.
pub(super) async fn pending_flows_expire_and_are_consumed_once(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = SecondsClock::at(T0);
    let (_, store) = stores(&db, clock.clone()).await;
    let (expiring, _) = pending_flow(&db, &store, "expiring").await;
    let (raced, _) = pending_flow(&db, &store, "raced").await;
    let expires = T0 + i64::from(PENDING_TTL);
    clock.set(expires - 1);
    assert!(
        lock_pending(&db, &store, &expiring, &browser())
            .await
            .is_some()
    );
    clock.set(T0 - 3_600);
    assert!(
        lock_pending(&db, &store, &expiring, &browser())
            .await
            .is_some(),
        "an hour behind: still live"
    );
    clock.set(expires);
    clock.advance_micros(-1);
    assert!(
        lock_pending(&db, &store, &expiring, &browser())
            .await
            .is_some(),
        "one microsecond before expires_at"
    );
    clock.advance_micros(1);
    assert_eq!(
        consume_pending(&db, &store, &expiring, &browser())
            .await
            .expect("expired"),
        None
    );
    clock.set(T0 + 10);
    let barrier = Arc::new(tokio::sync::Barrier::new(8));
    let tasks: Vec<_> = racing_connections(&database, &db, 8)
        .await
        .into_iter()
        .map(|db| {
            let (store, barrier, raced) = (store.clone(), barrier.clone(), raced.clone());
            tokio::spawn(async move {
                barrier.wait().await;
                consume_pending(&db, &store, &raced, &browser()).await
            })
        })
        .collect();
    let mut winners = 0;
    for task in tasks {
        if task
            .await
            .expect("task")
            .expect("no contender fails")
            .is_some()
        {
            winners += 1;
        }
    }
    assert_eq!(winners, 1);
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Pending flows also compare their expiry at microsecond precision on every backend.
pub(super) async fn pending_expiry_has_microsecond_precision(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = SecondsClock::at(T0);
    let (_, store) = stores(&db, clock.clone()).await;
    let (live, _) = pending_flow(&db, &store, "micro-live").await;
    let (dead, _) = pending_flow(&db, &store, "micro-dead").await;
    let reading = T0 + 60;
    set_pending_expiry(&db, &live, at(reading) + MICROSECOND).await;
    set_pending_expiry(&db, &dead, at(reading) - MICROSECOND).await;
    clock.set(reading);
    assert_eq!(
        lock_pending(&db, &store, &live, &browser())
            .await
            .expect("live one microsecond before its expiry")
            .expires_at,
        at(reading) + MICROSECOND
    );
    assert_eq!(
        lock_pending(&db, &store, &dead, &browser()).await,
        None,
        "dead one microsecond after its expiry"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// D1 for the pending insert (`PostgreSQL` and `MySQL`), as for login flows: a pending flow whose
/// insert waited for another transaction's insert of the same key is dated after the wait.
#[cfg(feature = "database-container-tests")]
pub(super) async fn a_pending_insert_reads_the_clock_after_the_insert(backend: Backend) {
    let (database, db) = backend.open().await;
    let (_, store) = stores(&db, SecondsClock::at(T0)).await;
    // The waiter's store, built before anything holds a lock.
    let clock = Arc::new(LockAwareClock::new(T0, T0 + 60));
    let (_, waiting) = stores(&db, clock.clone()).await;
    let origin = consumed_origin(&db, &store, "origin").await;
    let flow = FlowHash::of("contended-pending");
    let mut connections = racing_connections(&database, &db, 2).await;
    let (waiter_db, holder_db) = (
        connections.pop().expect("one"),
        connections.pop().expect("two"),
    );
    let scenario = Scenario::new();
    let inserted = scenario.arm("external_auth_flows.inserted").expect("arm");
    let holder = scenario.spawn("holder", {
        let (store, origin, flow) = (store.clone(), origin.clone(), flow.clone());
        async move { insert_pending(&holder_db, &store, &origin, &flow, Then::RollBack).await }
    });
    let holder_paused = inserted.reached().await.expect("the holder inserted");
    let session = Session::of(&waiter_db).await.unwrap().expect("not SQLite");
    let waiter = scenario.spawn("waiter", {
        let (origin, flow) = (origin.clone(), flow.clone());
        async move { insert_pending(&waiter_db, &waiting, &origin, &flow, Then::Commit).await }
    });
    let mut waiter = tokio::spawn(waiter.join());
    wait_for_lock_waiter(&db, &[session], &mut waiter, "insert waits").await;
    clock.release();
    holder_paused.release();
    assert!(matches!(
        holder.join().await.expect("holder"),
        Err(ExternalAuthStoreError::Clock(_))
    ));
    let waiter_paused = inserted.reached().await.expect("the waiter inserted");
    assert_eq!(
        clock.reads_while_held(),
        0,
        "no clock read before the insert"
    );
    waiter_paused.release();
    let created = waiter.await.unwrap().expect("waiter").expect("insert");
    assert_eq!(created.created_at, at(T0 + 60));
    assert_eq!(created.expires_at, at(T0 + 60 + i64::from(PENDING_TTL)));
    assert_eq!(clock.reads_while_held(), 0);
    assert_eq!(
        lock_pending(
            &db,
            &stores(&db, SecondsClock::at(T0 + 60 + i64::from(PENDING_TTL) - 1),)
                .await
                .1,
            &flow,
            &browser(),
        )
        .await,
        Some(created),
        "stored as returned, live for its whole lifetime after the wait"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Asking for mail moves a live flow's expiry to 15 minutes from now, never earlier than it was
/// and never past 60 minutes after its creation (O63); a flow at its cap, consumed, or another
/// browser's moves nothing.
pub(super) async fn an_extension_stops_at_the_cap(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = SecondsClock::at(T0);
    let (_, store) = stores(&db, clock.clone()).await;
    let (flow, created) = pending_flow(&db, &store, "extended").await;
    assert_eq!(created.expires_at, at(T0 + i64::from(PENDING_TTL)));
    clock.set(T0 + 100);
    assert_eq!(
        extend(&db, &store, &flow, &browser()).await,
        Some(created.expires_at),
        "never earlier"
    );
    assert_eq!(extend(&db, &store, &flow, &other_browser()).await, None);
    clock.set(T0 + 1500);
    assert_eq!(
        extend(&db, &store, &flow, &browser()).await,
        Some(at(T0 + 2400))
    );
    clock.set(T0 + 2300);
    assert_eq!(
        extend(&db, &store, &flow, &browser()).await,
        Some(at(T0 + 3200))
    );
    clock.set(T0 + 3100);
    assert_eq!(
        extend(&db, &store, &flow, &browser()).await,
        Some(at(T0 + 3600)),
        "capped at 60 minutes"
    );
    clock.set(T0 + 3599);
    assert_eq!(
        extend(&db, &store, &flow, &browser()).await,
        Some(at(T0 + 3600)),
        "at the cap"
    );
    assert_eq!(
        lock_pending(&db, &store, &flow, &browser())
            .await
            .map(|flow| flow.expires_at),
        Some(at(T0 + 3600)),
        "stored"
    );
    clock.set(T0 + 3600);
    assert_eq!(
        extend(&db, &store, &flow, &browser()).await,
        None,
        "dead at the cap"
    );
    clock.set(T0 + 10);
    let (fresh, _) = pending_flow(&db, &store, "consumed").await;
    let _consumed = consume_pending(&db, &store, &fresh, &browser())
        .await
        .expect("consume");
    assert_eq!(extend(&db, &store, &fresh, &browser()).await, None);
    db.close().await.expect("close");
    database.cleanup().await;
}
