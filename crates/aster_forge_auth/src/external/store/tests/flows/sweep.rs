//! Expired-flow cleanups against real servers (#543): each table's batch deletes through
//! `KeyOrdered` with `SKIP LOCKED`, so cleanups never wait for a sign-in step or for each other.

#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use super::*;

/// Two cleanups run at once over the same expired flows while a sign-in step holds one of them.
/// Their lock waits are short, so a wait would fail them: each skips what the step or the other
/// cleanup holds, between them they delete every other expired flow once (login flows and the
/// pending flow), and the held flow stays for a later run, which deletes it once it is free.
/// `PostgreSQL` and `MySQL` only: on `SQLite` a held write lock blocks every writer.
pub(super) async fn concurrent_cleanups_skip_held_flows(backend: Backend) {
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
    let mut connections = independent_connections(&database, 3).await;
    let (holder_db, first_db, second_db) = (
        connections.pop().expect("one"),
        connections.pop().expect("two"),
        connections.pop().expect("three"),
    );
    // The cleanups' stores, each on its own one-connection pool, built before anything is held.
    short_lock_waits(&first_db).await.expect("short lock waits");
    short_lock_waits(&second_db)
        .await
        .expect("short lock waits");
    let (_, first) = stores(&first_db, clock.clone()).await;
    let (_, second) = stores(&second_db, clock.clone()).await;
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

    let (by_first, by_second) = tokio::join!(
        first.delete_expired(NonZeroU32::MAX),
        second.delete_expired(NonZeroU32::MAX)
    );
    let by_first = by_first.expect("no wait, no deadlock");
    let by_second = by_second.expect("no wait, no deadlock");
    assert_eq!(
        by_first + by_second,
        7,
        "each free expired flow deleted once"
    );
    assert_eq!(count(&db, LOGIN_TABLE).await, 1, "the held login stays");
    assert_eq!(count(&db, PENDING_TABLE).await, 0);

    aster_forge_db::transaction::rollback(holding)
        .await
        .expect("release");
    assert_eq!(
        first.delete_expired(NonZeroU32::MAX).await.expect("delete"),
        1,
        "freed, the held login goes on the next run"
    );
    first_db.close().await.expect("close");
    second_db.close().await.expect("close");
    holder_db.close().await.expect("close");
    db.close().await.expect("close");
    database.cleanup().await;
}
