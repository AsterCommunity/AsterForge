//! Pagination, deletes in place of the product's cascades, and the error texts (D6).

use super::super::flows::{PENDING_TABLE, pending_flow};
use super::*;

/// Pages are ordered by link time then id, hold at most the limit (clamped to the maximum), never
/// repeat or skip an identity when one is unlinked between pages, and show only the account's.
pub(super) async fn pages_are_stable(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = SecondsClock::at(T0);
    let (store, _) = stores(&db, clock.clone()).await;
    let mut expected = Vec::new();
    for (index, time) in [T0, T0, T0 + 1, T0 + 2, T0 + 2].into_iter().enumerate() {
        clock.set(time);
        let provider = ProviderId::new(10 + i64::try_from(index).expect("index"));
        expected.push(linked(&db, &store, ALICE, provider, (ISSUER, &format!("a{index}"))).await);
    }
    linked(&db, &store, BOB, GITHUB, (ISSUER, "bob")).await;
    let two = NonZeroU32::new(2).expect("limit");
    let first = store
        .list_for_account(ALICE, None, two)
        .await
        .expect("first");
    assert_eq!(first.items, expected[..2]);
    let cursor = first.next.expect("more");
    assert_eq!(cursor, expected[1].cursor());
    // Unlinking a seen identity changes nothing ahead of the cursor.
    assert!(
        unlink(&db, &store, ALICE, expected[0].id)
            .await
            .expect("unlink")
    );
    let second = store
        .list_for_account(ALICE, Some(cursor), two)
        .await
        .expect("second");
    assert_eq!(second.items, expected[2..4]);
    let third = store
        .list_for_account(ALICE, second.next, two)
        .await
        .expect("third");
    assert_eq!(third.items, expected[4..]);
    assert_eq!(third.next, None);
    let all = store
        .list_for_account(ALICE, None, NonZeroU32::MAX)
        .await
        .expect("clamped");
    assert_eq!(all.items, expected[1..]);
    assert_eq!(MAX_IDENTITY_PAGE, 100);
    db.close().await.expect("close");
    database.cleanup().await;
}

/// An oversized page request returns exactly [`MAX_IDENTITY_PAGE`] identities and a cursor, and
/// the next page the rest: 103 identities of one account, all linked in the same second (so the
/// order is by id).
pub(super) async fn an_oversized_page_is_clamped(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = SecondsClock::at(T0);
    let (store, _) = stores(&db, clock.clone()).await;
    let mut expected = Vec::new();
    for index in 0..103_i64 {
        expected.push(
            linked(
                &db,
                &store,
                CAROL,
                ProviderId::new(1_000 + index),
                (ISSUER, &format!("c{index}")),
            )
            .await,
        );
    }
    let first = store
        .list_for_account(CAROL, None, NonZeroU32::MAX)
        .await
        .expect("first");
    assert_eq!(first.items.len(), 100);
    assert_eq!(first.items, expected[..100]);
    let cursor = first.next.expect("a cursor past the clamp");
    assert_eq!(cursor, expected[99].cursor());
    let rest = store
        .list_for_account(CAROL, Some(cursor), NonZeroU32::MAX)
        .await
        .expect("rest");
    assert_eq!(rest.items, expected[100..]);
    assert_eq!(rest.next, None);
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Account deletion removes the held account's identities and pending offers only; provider deletion, in a
/// transaction holding no account, removes the provider's identities of every account.
pub(super) async fn deletes_replace_the_cascades(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = SecondsClock::at(T0);
    let (store, flows) = stores(&db, clock.clone()).await;
    // A pending sign-in's offer to link to each account: the account's deletion takes its own.
    for (name, account) in [("alice-offer", ALICE), ("bob-offer", BOB)] {
        let (flow, _) = pending_flow(&db, &flows, name).await;
        db.execute_sql(&format!(
            "UPDATE {PENDING_TABLE} SET offer_account_id = {}, offer_basis = 'confirmed_email', \
             offer_email = 'owner@example.com' WHERE flow_hash = '{}'",
            account.get(),
            flow.as_str()
        ))
        .await
        .expect("offer");
    }
    linked(&db, &store, ALICE, GITHUB, (ISSUER, "a1")).await;
    linked(&db, &store, ALICE, MIRROR, (ISSUER, "a2")).await;
    linked(&db, &store, BOB, GITHUB, (ISSUER, "b1")).await;
    let bob_mirror = linked(&db, &store, BOB, MIRROR, (ISSUER, "b2")).await;
    let accounts = accounts_of(&db).await;
    let removed: Outcome<u64> = with_transaction(&AuthConnection::new(&db), async |auth| {
        let held = hold(&accounts, auth, ALICE).await.advance::<Identity>();
        store.delete_account_in(held.auth()).await
    })
    .await;
    assert_eq!(removed.expect("delete account"), 2);
    assert_eq!(row_count(&db).await, 2);
    let offers = db
        .query_all_raw(sea_orm::Statement::from_string(
            db.get_database_backend(),
            format!(
                "SELECT offer_account_id FROM {PENDING_TABLE} WHERE offer_account_id IS NOT NULL"
            ),
        ))
        .await
        .expect("offers")
        .into_iter()
        .map(|row| row.try_get_by_index::<i64>(0).expect("account"))
        .collect::<Vec<_>>();
    assert_eq!(
        offers,
        [BOB.get()],
        "the deleted account's offer went, another's stayed"
    );
    let removed: Outcome<u64> = with_transaction(&AuthConnection::new(&db), async |auth| {
        let anonymous: AuthTxn<'_, Identity, NoAccount> = auth.advance();
        store.delete_for_provider_in(&anonymous, GITHUB).await
    })
    .await;
    assert_eq!(removed.expect("delete provider"), 1);
    assert_eq!(find(&store, (ISSUER, "b1")).await, None);
    assert_eq!(find(&store, (ISSUER, "b2")).await, Some(bob_mirror));
    db.close().await.expect("close");
    database.cleanup().await;
}

/// D6: with the table dropped at runtime, a database error's `Display` has no driver text and its
/// `source()` is the classified `DbError`, whose `Debug` and chain print none either (#261).
pub(super) async fn database_errors_hide_driver_text(backend: Backend) {
    let (database, db) = backend.open().await;
    let (store, _) = stores(&db, SecondsClock::at(T0)).await;
    db.execute_sql(&format!("DROP TABLE {TABLE}"))
        .await
        .expect("drop");
    let error = store
        .find(&ns(ISSUER), &sub("x"))
        .await
        .expect_err("no table");
    assert_eq!(
        error.to_string(),
        "the external auth database operation failed"
    );
    let source = std::error::Error::source(&error).expect("source");
    assert!(source.downcast_ref::<aster_forge_db::DbError>().is_some());
    let shown = rendered(&error);
    assert!(!shown.contains(TABLE), "{shown}");
    db.close().await.expect("close");
    database.cleanup().await;
}

// --- Backends ------------------------------------------------------------------------------------

/// An offer another sign-in holds (its pending flow locked, as a step locks it) is skipped, not
/// waited for: the account's deletion goes on at once and leaves that offer to expire (it links
/// nobody: a link needs the live account's lock). `PostgreSQL` and `MySQL`; on `SQLite` the
/// writer lock serializes the two transactions anyway.
pub(super) async fn a_held_offer_is_skipped(backend: Backend) {
    use super::super::flows::{PENDING_TABLE, pending_flow};
    use crate::testing::independent_connections;

    let (database, db) = backend.open().await;
    let clock = SecondsClock::at(T0);
    let (store, flows) = stores(&db, clock.clone()).await;
    let (flow, _) = pending_flow(&db, &flows, "held-offer").await;
    db.execute_sql(&format!(
        "UPDATE {PENDING_TABLE} SET offer_account_id = {}, offer_basis = 'password' \
         WHERE flow_hash = '{}'",
        ALICE.get(),
        flow.as_str()
    ))
    .await
    .expect("offer");
    let other = independent_connections(&database, 1)
        .await
        .pop()
        .expect("a second pool");
    let (locked, release) = (
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );
    let holder = tokio::spawn({
        let (locked, release, flow) = (locked.clone(), release.clone(), flow.clone());
        async move {
            let held: Outcome<()> = with_transaction(&AuthConnection::new(&other), async |auth| {
                let txn = auth.transaction();
                txn.execute_sql(&format!(
                    "SELECT flow_hash FROM {PENDING_TABLE} WHERE flow_hash = '{}' FOR UPDATE",
                    flow.as_str()
                ))
                .await
                .expect("lock the flow");
                locked.notify_one();
                release.notified().await;
                Ok(())
            })
            .await;
            held.expect("the holder");
            other.close().await.expect("close");
        }
    });
    locked.notified().await;
    let accounts = accounts_of(&db).await;
    let deleted = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        with_transaction(&AuthConnection::new(&db), async |auth| {
            let held = hold(&accounts, auth, ALICE).await.advance::<Identity>();
            store.delete_account_in(held.auth()).await
        }),
    )
    .await
    .expect("the deletion does not wait for the held offer");
    deleted.expect("delete account");
    release.notify_one();
    holder.await.expect("holder");
    let offers = db
        .query_all_raw(sea_orm::Statement::from_string(
            db.get_database_backend(),
            format!("SELECT flow_hash FROM {PENDING_TABLE} WHERE offer_account_id IS NOT NULL"),
        ))
        .await
        .expect("offers");
    assert_eq!(
        offers.len(),
        1,
        "the held offer was skipped, left to expire"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}
