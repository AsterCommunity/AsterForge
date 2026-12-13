//! Expired-flow cleanups against real servers (#543): each table goes through
//! `delete_in_batches`, `KeyOrdered` with `SKIP LOCKED`, so a cleanup never waits for a sign-in
//! step or for another cleanup.

#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use std::time::Duration;

use super::*;

/// A cleanup runs while a sign-in step holds one expired flow. Its lock waits are short, so a
/// wait would fail it: it skips the held flow, deletes every other expired flow (login flows and
/// the pending flow), and the held flow stays for a later run, which deletes it once it is free.
/// `PostgreSQL` and `MySQL` only: on `SQLite` a held write lock blocks every writer.
pub(super) async fn a_cleanup_skips_a_held_flow(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = SecondsClock::at(T0);
    let (_, store) = stores(&db, clock.clone()).await;
    let held = StateHash::of("held");
    start(&db, &store, new_login(&held, &browser()))
        .await
        .expect("held login");
    for index in 0..5 {
        let state = StateHash::of(&format!("old-{index}"));
        start(&db, &store, new_login(&state, &browser()))
            .await
            .expect("start");
    }
    pending_flow(&db, &store, "old-pending").await;
    clock.set(T0 + i64::from(PENDING_TTL));
    // Expired: the held login, five more, the pending flow's own login and the pending flow.
    let mut connections = independent_connections(&database, 2).await;
    let (holder_db, cleanup_db) = (
        connections.pop().expect("one"),
        connections.pop().expect("two"),
    );
    // The cleanup's store, on its own one-connection pool, built before anything is held.
    short_lock_waits(&cleanup_db)
        .await
        .expect("short lock waits");
    let (_, cleanup) = stores(&cleanup_db, clock.clone()).await;
    let holding = aster_forge_db::transaction::begin_write(&holder_db)
        .await
        .expect("begin");
    holding
        .execute_sql(&format!(
            "SELECT state_hash FROM {LOGIN_TABLE} WHERE state_hash = '{}' FOR UPDATE",
            held.as_str()
        ))
        .await
        .expect("a sign-in step holds the flow");

    // The batch after the free flows holds only the held one: it deletes nothing and ends the
    // call (selecting it again would never end, and the timeout fails the test).
    let removed = tokio::time::timeout(
        Duration::from_secs(10),
        cleanup.delete_expired(NonZeroU32::MAX),
    )
    .await
    .expect("a batch of held rows ends the call")
    .expect("no wait");
    assert_eq!(removed, 7, "every free expired flow");
    assert_eq!(count(&db, LOGIN_TABLE).await, 1, "the held login stays");
    assert_eq!(count(&db, PENDING_TABLE).await, 0);

    aster_forge_db::transaction::rollback(holding)
        .await
        .expect("release");
    assert_eq!(
        cleanup
            .delete_expired(NonZeroU32::MAX)
            .await
            .expect("delete"),
        1,
        "freed, the held login goes on the next run"
    );
    cleanup_db.close().await.expect("close");
    holder_db.close().await.expect("close");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Two cleanups overlap: the first pauses after deleting its batch, before it commits, so it
/// holds every expired flow. The second, with short lock waits, selects the same rows, skips them
/// all and returns 0 at once: a batch that deleted nothing ends the call (selecting the same held
/// rows again would never end, and the timeout fails the test). Once the first commits, it has
/// deleted every flow once. `PostgreSQL` and `MySQL` only, as above.
pub(super) async fn a_cleanup_skips_a_batch_another_cleanup_holds(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = SecondsClock::at(T0);
    let (_, store) = stores(&db, clock.clone()).await;
    for index in 0..3 {
        let state = StateHash::of(&format!("old-{index}"));
        start(&db, &store, new_login(&state, &browser()))
            .await
            .expect("start");
    }
    clock.set(T0 + i64::from(LOGIN_TTL));
    let mut connections = independent_connections(&database, 2).await;
    let (first_db, second_db) = (
        connections.pop().expect("one"),
        connections.pop().expect("two"),
    );
    short_lock_waits(&second_db)
        .await
        .expect("short lock waits");
    let (_, first) = stores(&first_db, clock.clone()).await;
    let (_, second) = stores(&second_db, clock.clone()).await;
    let scenario = Scenario::new();
    let deleted = scenario.arm("retention.batch.deleted").expect("arm");
    let first_cleanup = scenario.spawn("first", async move {
        first.delete_expired(NonZeroU32::MAX).await
    });
    let paused = deleted
        .reached()
        .await
        .expect("the first cleanup deleted its batch");

    let by_second = tokio::time::timeout(
        Duration::from_secs(10),
        second.delete_expired(NonZeroU32::MAX),
    )
    .await
    .expect("a batch of held rows ends the call")
    .expect("no wait");
    assert_eq!(by_second, 0, "every expired flow is the first cleanup's");

    // The first cleanup's next batches (empty) pass the point.
    deleted.disarm();
    paused.release();
    assert_eq!(
        first_cleanup.join().await.expect("first").expect("delete"),
        3,
        "each expired flow deleted once"
    );
    assert_eq!(count(&db, LOGIN_TABLE).await, 0);
    first_db.close().await.expect("close");
    second_db.close().await.expect("close");
    db.close().await.expect("close");
    database.cleanup().await;
}
