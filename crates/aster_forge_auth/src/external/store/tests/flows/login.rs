//! Login flows: binding, single use, concurrent callbacks, expiry and clock reads.

#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use super::*;

/// A login flow is consumed once, by its own browser, until it expires at `expires_at` exactly.
/// Another browser's callback consumes nothing, so it cannot burn the flow.
pub(super) async fn login_flows_are_bound_and_single_use(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = SecondsClock::at(T0);
    let (_, store) = stores(&db, clock.clone()).await;
    let (state, binding) = (StateHash::of("state-1"), browser());
    let expires_at = start(&db, &store, new_login(&state, &binding))
        .await
        .expect("start");
    assert_eq!(expires_at, at(T0 + i64::from(LOGIN_TTL)));
    assert_eq!(
        consume_login(&db, &store, &state, &other_browser())
            .await
            .expect("other browser"),
        None
    );
    assert_eq!(
        consume_login(&db, &store, &StateHash::of("state-2"), &binding)
            .await
            .expect("unknown"),
        None
    );
    clock.set(T0 + i64::from(LOGIN_TTL) - 1);
    let consumed = consume_login(&db, &store, &state, &binding)
        .await
        .expect("consume")
        .expect("live one second before expiry");
    assert_eq!(consumed.provider(), GITHUB);
    assert_eq!(consumed.nonce(), Some("nonce-1"));
    assert_eq!(consumed.pkce_verifier(), Some("verifier-1"));
    assert_eq!(
        consumed.redirect_uri(),
        "https://drive.example.com/api/auth/external/callback"
    );
    assert_eq!(consumed.return_path(), "/files");
    let stored = stored_login(&db, &state).await;
    assert_eq!(stored.browser_binding_hash, binding.as_str());
    assert_eq!(stored.created_at, at(T0));
    assert_eq!(stored.expires_at, expires_at);
    assert_eq!(
        consume_login(&db, &store, &state, &binding)
            .await
            .expect("again"),
        None,
        "single use"
    );

    let (late, late_binding) = (StateHash::of("state-3"), browser());
    clock.set(T0);
    start(&db, &store, new_login(&late, &late_binding))
        .await
        .expect("start");
    clock.set(T0 + i64::from(LOGIN_TTL));
    assert_eq!(
        consume_login(&db, &store, &late, &late_binding)
            .await
            .expect("expired"),
        None,
        "dead at expires_at"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Eight callbacks of one flow at once: exactly one gets it.
pub(super) async fn concurrent_callbacks_have_one_winner(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = SecondsClock::at(T0);
    let (_, store) = stores(&db, clock.clone()).await;
    let (state, binding) = (StateHash::of("raced"), browser());
    start(&db, &store, new_login(&state, &binding))
        .await
        .expect("start");
    let barrier = Arc::new(tokio::sync::Barrier::new(8));
    let tasks: Vec<_> = racing_connections(&database, &db, 8)
        .await
        .into_iter()
        .map(|db| {
            let (store, barrier, state, binding) = (
                store.clone(),
                barrier.clone(),
                state.clone(),
                binding.clone(),
            );
            tokio::spawn(async move {
                barrier.wait().await;
                consume_login(&db, &store, &state, &binding).await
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

/// D1 (`PostgreSQL` and `MySQL`): a callback that waited for the flow's row lock judges expiry
/// by the time after the wait. The clock reads one second before expiry while another
/// transaction holds the row and the expiry itself after; the waiting callback gets nothing.
#[cfg(feature = "database-container-tests")]
pub(super) async fn a_callback_reads_the_clock_after_the_lock(backend: Backend) {
    let (database, db) = backend.open().await;
    let (_, store) = stores(&db, SecondsClock::at(T0)).await;
    // The waiter's store, built before anything holds a lock.
    let expires = T0 + i64::from(LOGIN_TTL);
    let clock = Arc::new(LockAwareClock::new(expires - 1, expires));
    let (_, waiting) = stores(&db, clock.clone()).await;
    let (state, binding) = (StateHash::of("waited"), browser());
    start(&db, &store, new_login(&state, &binding))
        .await
        .expect("start");
    let mut connections = racing_connections(&database, &db, 2).await;
    let (waiter, holder) = (
        connections.pop().expect("one"),
        connections.pop().expect("two"),
    );
    let holding = aster_forge_db::transaction::begin_write(&holder)
        .await
        .expect("begin");
    holding
        .execute_sql(&format!(
            "SELECT state_hash FROM {LOGIN_TABLE} WHERE state_hash = '{}' FOR UPDATE",
            state.as_str()
        ))
        .await
        .expect("hold the row");
    let session = Session::of(&waiter).await.unwrap().expect("not SQLite");
    let mut consuming = tokio::spawn({
        let (state, binding) = (state.clone(), binding.clone());
        async move { consume_login(&waiter, &waiting, &state, &binding).await }
    });
    wait_for_lock_waiter(&db, &[session], &mut consuming, "consume waits").await;
    clock.release();
    aster_forge_db::transaction::commit(holding)
        .await
        .expect("release the row");
    assert_eq!(consuming.await.expect("task").expect("consume"), None);
    assert_eq!(clock.reads_while_held(), 0, "no clock read before the lock");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A consumption whose callback fails afterwards rolls back: the flow stays consumable.
pub(super) async fn a_consumption_rolls_back_with_the_transaction(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = SecondsClock::at(T0);
    let (_, store) = stores(&db, clock.clone()).await;
    let (state, binding) = (StateHash::of("rolled"), browser());
    start(&db, &store, new_login(&state, &binding))
        .await
        .expect("start");
    let result: Outcome<()> = with_transaction(&AuthConnection::new(&db), async |auth| {
        let flow_stage = auth.advance::<Flow>();
        let consumed = store
            .consume_login_in(&flow_stage, &state, &binding)
            .await?;
        assert!(consumed.is_some());
        Err(ExternalAuthStoreError::Clock(
            aster_forge_utils::time::TimestampProblem::AfterYear9999,
        ))
    })
    .await;
    assert!(result.is_err());
    assert!(
        consume_login(&db, &store, &state, &binding)
            .await
            .expect("consume")
            .is_some()
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Expiry is compared at microsecond precision on every backend: a flow whose stored expiry is
/// one microsecond after the reading is live and reads back with that expiry, and one whose
/// expiry is one microsecond before it is dead.
pub(super) async fn login_expiry_has_microsecond_precision(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = SecondsClock::at(T0);
    let (_, store) = stores(&db, clock.clone()).await;
    let (live, dead, binding) = (
        StateHash::of("micro-live"),
        StateHash::of("micro-dead"),
        browser(),
    );
    for state in [&live, &dead] {
        start(&db, &store, new_login(state, &binding))
            .await
            .expect("start");
    }
    let reading = T0 + 60;
    set_login_expiry(&db, &live, at(reading) + MICROSECOND).await;
    set_login_expiry(&db, &dead, at(reading) - MICROSECOND).await;
    clock.set(reading);
    let consumed = consume_login(&db, &store, &live, &binding)
        .await
        .expect("consume")
        .expect("live one microsecond before its expiry");
    let _ = consumed;
    assert_eq!(
        stored_login(&db, &live).await.expires_at,
        at(reading) + MICROSECOND
    );
    assert_eq!(
        consume_login(&db, &store, &dead, &binding)
            .await
            .expect("consume"),
        None,
        "dead one microsecond after its expiry"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// D1 for inserts (`PostgreSQL` and `MySQL`): a login flow whose insert waited for a lock is
/// dated after the wait and lives its whole lifetime from then. Another transaction inserted the
/// same key and pauses after its insert, holding the key; the second insert waits for it (seen in
/// the lock-wait view) while the clock reads `T0`. The clock then moves to `T0 + 60` and the
/// first rolls back; the second, paused right after its insert, has read no clock yet, and its
/// flow is created at `T0 + 60`.
#[cfg(feature = "database-container-tests")]
pub(super) async fn a_login_insert_reads_the_clock_after_the_insert(backend: Backend) {
    let (database, db) = backend.open().await;
    let (_, store) = stores(&db, SecondsClock::at(T0)).await;
    // The waiter's store, built before anything holds a lock.
    let clock = Arc::new(LockAwareClock::new(T0, T0 + 60));
    let (_, waiting) = stores(&db, clock.clone()).await;
    let (state, binding) = (StateHash::of("contended"), browser());
    let mut connections = racing_connections(&database, &db, 2).await;
    let (waiter_db, holder_db) = (
        connections.pop().expect("one"),
        connections.pop().expect("two"),
    );
    let scenario = Scenario::new();
    let inserted = scenario.arm("external_auth_flows.inserted").expect("arm");
    let holder = scenario.spawn("holder", {
        let (store, state, binding) = (store.clone(), state.clone(), binding.clone());
        async move { start_rolled_back(&holder_db, &store, new_login(&state, &binding)).await }
    });
    let holder_paused = inserted.reached().await.expect("the holder inserted");
    let session = Session::of(&waiter_db).await.unwrap().expect("not SQLite");
    let waiter = scenario.spawn("waiter", {
        let (state, binding) = (state.clone(), binding.clone());
        async move { start(&waiter_db, &waiting, new_login(&state, &binding)).await }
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
    let expires_at = waiter.await.unwrap().expect("waiter").expect("start");
    assert_eq!(expires_at, at(T0 + 60 + i64::from(LOGIN_TTL)));
    assert_eq!(clock.reads_while_held(), 0);
    let (_, later) = stores(&db, SecondsClock::at(T0 + 60 + i64::from(LOGIN_TTL) - 1)).await;
    let consumed = consume_login(&db, &later, &state, &binding)
        .await
        .expect("consume")
        .expect("live for its whole lifetime after the wait");
    let _ = consumed;
    assert_eq!(stored_login(&db, &state).await.created_at, at(T0 + 60));
    db.close().await.expect("close");
    database.cleanup().await;
}
