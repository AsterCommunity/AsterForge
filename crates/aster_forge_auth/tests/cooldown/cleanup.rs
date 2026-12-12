//! Expired-cooldown deletion, restarts during cleanup and database error text.

use super::*;

/// `delete_expired` deletes at most `limit` ended cooldowns, oldest first, across its batches of
/// 256, and never a running one.
pub(super) async fn delete_expired_honours_the_limit(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    // 260 cooldowns (one per flow, started a second apart) that end, and one that runs.
    for index in 0..260 {
        let flow = flow(index);
        assert_eq!(
            start(
                &db,
                &store,
                &RESET,
                &[CooldownSubject::Subject(&flow)],
                period(10)
            )
            .await,
            AllowanceDecision::Taken
        );
        clock.advance(1);
    }
    let alice = address("alice@example.com");
    let running = [CooldownSubject::Address(&alice)];
    assert_eq!(
        start(&db, &store, &RESET, &running, period(60)).await,
        AllowanceDecision::Taken
    );
    clock.set(T0 + 259 + 10);
    let limit = |n| NonZeroU32::new(n).expect("limit");
    assert_eq!(store.delete_expired(limit(2)).await.expect("delete"), 2);
    // The two oldest went (ending at t0 + 10 and t0 + 11): the third flow's is the oldest left.
    assert_eq!(ended_by(&db, T0 + 11).await, 0);
    assert_eq!(ended_by(&db, T0 + 12).await, 1);
    assert_eq!(
        store.delete_expired(limit(257)).await.expect("delete"),
        257,
        "more than one batch"
    );
    assert_eq!(
        store.delete_expired(limit(1000)).await.expect("delete"),
        1,
        "the last ended row; the running ones stay"
    );
    assert_eq!(row_count(&db).await, 1);
    assert_eq!(
        start(&db, &store, &RESET, &running, period(60)).await,
        cooling(51),
        "still running"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A cooldown restarted between `delete_expired`'s select and its delete survives, even when the
/// restarting instance's clock lags the cleanup's by more than the period (so the new end is
/// still before the cleanup's `now`): the delete is fenced on the `available_at` it selected.
pub(super) async fn a_restart_during_cleanup_survives_clock_skew(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let cleanup_store = ready_store(&db, ManualClock::at(T0 + 100)).await;
    let alice = address("alice@example.com");
    let subjects = [CooldownSubject::Address(&alice)];
    assert_eq!(
        start(&db, &store, &RESET, &subjects, period(10)).await,
        AllowanceDecision::Taken
    );
    let scenario = Scenario::new();
    let selected = scenario
        .arm("verification_cleanup.expired_selected")
        .expect("arm");
    let cleanup = scenario.spawn("cleanup", async move {
        cleanup_store
            .delete_expired(NonZeroU32::new(10).expect("limit"))
            .await
    });
    let cleanup_paused = selected
        .reached()
        .await
        .expect("the cleanup selected the row");
    // Another instance, its clock 50 seconds behind the cleanup's, restarts the cooldown: it
    // ends at t0 + 60, before the cleanup's now (t0 + 100).
    clock.set(T0 + 50);
    assert_eq!(
        start(&db, &store, &RESET, &subjects, period(10)).await,
        AllowanceDecision::Taken
    );
    cleanup_paused.release();
    assert_eq!(
        cleanup.join().await.expect("cleanup").expect("delete"),
        0,
        "the restarted row is not the one it selected"
    );
    clock.set(T0 + 55);
    assert_eq!(
        start(&db, &store, &RESET, &subjects, period(10)).await,
        cooling(5),
        "the restarted cooldown still runs"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// D6: with the table dropped at runtime, a database error's `Display` has no driver text and its
/// `source()` is the classified `DbError`.
pub(super) async fn database_errors_hide_driver_text(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    db.execute_sql(&format!("DROP TABLE {TABLE}"))
        .await
        .expect("drop");
    let alice = address("alice@example.com");
    let errors = [
        start_holding(
            &db,
            &store,
            None,
            &RESET,
            &[CooldownSubject::Address(&alice)],
            period(60),
        )
        .await
        .expect_err("no table"),
        store
            .delete_expired(NonZeroU32::new(1).expect("limit"))
            .await
            .expect_err("no table"),
    ];
    for error in errors {
        assert_eq!(error.to_string(), "the cooldown database operation failed");
        let source = std::error::Error::source(&error).expect("source");
        assert!(source.downcast_ref::<aster_forge_db::DbError>().is_some());
    }
    db.close().await.expect("close");
    database.cleanup().await;
}

/// `delete_account_in` removes the held account's cooldowns of every purpose, in the caller's
/// transaction, and nothing else: not another account's (70 starts with 7), a flow's or the
/// address's.
pub(super) async fn deleting_an_account_removes_its_cooldowns(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = ready_store(&db, ManualClock::at(T0)).await;
    let (deleted, kept) = (AccountId::new(7), AccountId::new(70));
    let address = address("alice@example.com");
    let flow = flow(1);
    for account in [deleted, kept] {
        let subject = account_subject(&db, account).await;
        let subjects = [CooldownSubject::Subject(&subject)];
        for purpose in [&RESET, &EMAIL_CHANGE] {
            let started =
                start_holding(&db, &store, Some(account), purpose, &subjects, period(60)).await;
            assert_eq!(started.expect("start"), AllowanceDecision::Taken);
        }
    }
    let others = [
        CooldownSubject::Address(&address),
        CooldownSubject::Subject(&flow),
    ];
    let started = start(&db, &store, &RESET, &others, period(60)).await;
    assert_eq!(started, AllowanceDecision::Taken);
    assert_eq!(row_count(&db).await, 6);

    let accounts = accounts_of(&db).await;
    let delete = async |fail: bool| {
        with_transaction(&AuthConnection::new(&db), async |auth| {
            let cooling = hold(&accounts, auth, deleted).await.advance::<Cooldown>();
            let removed = store.delete_account_in(cooling.auth()).await?;
            if fail {
                return Err(CooldownStoreError::Clock(
                    aster_forge_utils::time::TimestampProblem::AfterYear9999,
                ));
            }
            Ok(removed)
        })
        .await
    };
    assert!(matches!(
        delete(true).await,
        Err(CooldownStoreError::Clock(
            aster_forge_utils::time::TimestampProblem::AfterYear9999
        ))
    ));
    assert_eq!(row_count(&db).await, 6, "a rollback keeps the cooldowns");
    assert_eq!(delete(false).await.expect("delete"), 2);
    assert_eq!(row_count(&db).await, 4);
    assert_eq!(delete(false).await.expect("delete again"), 0);

    // A later account with the same id starts fresh; the others still cool down.
    for (account, expected) in [(deleted, AllowanceDecision::Taken), (kept, cooling(60))] {
        let subject = account_subject(&db, account).await;
        let subjects = [CooldownSubject::Subject(&subject)];
        let decision =
            start_holding(&db, &store, Some(account), &RESET, &subjects, period(60)).await;
        assert_eq!(decision.expect("start"), expected, "{account:?}");
    }
    for other in others {
        let decision = start(&db, &store, &RESET, &[other], period(60)).await;
        assert_eq!(decision, cooling(60));
    }
    db.close().await.expect("close");
    database.cleanup().await;
}

/// An account's deletion (`delete_account_in`), its transaction still open, holds no other
/// account's slots: on `PostgreSQL` and `MySQL`, with short lock waits, the other account's first
/// take doesn't wait for it, whichever side of the deleted account's digests the other's falls.
/// The slots go one full key at a time in key order (#543), so on `MySQL` no scan of the key's
/// first column locks the gap beside them, where the other account's slots go.
#[cfg(feature = "database-container-tests")]
pub(super) async fn an_account_deletion_holds_no_other_accounts_slots(backend: Backend) {
    deletion_beside(backend, ALICE, BOB).await;
    deletion_beside(backend, BOB, ALICE).await;
}

/// `holding` deletes its slots and keeps its transaction open while `other` takes its first
/// slot: `other`'s take must not wait.
#[cfg(feature = "database-container-tests")]
async fn deletion_beside(backend: Backend, holding: AccountId, other: AccountId) {
    let (database, db) = backend.open().await;
    let store = ready_store(&db, ManualClock::at(T0)).await;
    let held_subject = account_subject(&db, holding).await;
    for purpose in [&RESET, &EMAIL_CHANGE] {
        let subjects = [CooldownSubject::Subject(&held_subject)];
        let started =
            start_holding(&db, &store, Some(holding), purpose, &subjects, period(60)).await;
        assert_eq!(started.expect("start"), AllowanceDecision::Taken);
    }
    let other_subject = account_subject(&db, other).await;
    let mut connections = independent_connections(&database, 2).await;
    let contender = connections.pop().expect("contender");
    let holder = connections.pop().expect("holder");
    aster_forge_db::testing::lock_wait::short_lock_waits(&contender)
        .await
        .expect("short lock waits");
    let accounts = accounts_of(&db).await;
    let (deleted, deleted_rx) = tokio::sync::oneshot::channel();
    let (release, released) = tokio::sync::oneshot::channel::<()>();
    let holdings = async {
        with_transaction(&AuthConnection::new(&holder), async |auth| {
            let cooling = hold(&accounts, auth, holding).await.advance::<Cooldown>();
            let removed = store.delete_account_in(cooling.auth()).await?;
            deleted.send(()).expect("the contender waits for it");
            released.await.expect("released");
            Ok::<_, CooldownStoreError>(removed)
        })
        .await
    };
    let others = async {
        deleted_rx
            .await
            .expect("the holding account deleted its slots");
        // Decide with the holding transaction open, assert after it ended.
        let subjects = [CooldownSubject::Subject(&other_subject)];
        let others = start_holding(
            &contender,
            &store,
            Some(other),
            &RESET,
            &subjects,
            period(60),
        )
        .await;
        release.send(()).expect("the holding transaction waits");
        others
    };
    let (holdings, others) = tokio::join!(holdings, others);
    assert_eq!(holdings.expect("the deletion commits"), 2);
    let others = others.unwrap_or_else(|error| {
        panic!("account {other}'s take waited for account {holding}'s open deletion: {error:?}")
    });
    assert_eq!(others, AllowanceDecision::Taken);
    contender.close().await.expect("close");
    holder.close().await.expect("close");
    db.close().await.expect("close");
    database.cleanup().await;
}
