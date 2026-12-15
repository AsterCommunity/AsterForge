//! Pagination, deletes in place of the product's cascades, and the error texts (D6).

#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    reason = "test code: a panic fails the test"
)]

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
    let first = store
        .list_for_account(ALICE, PageLimit::new(2, u64::MAX), None)
        .await
        .expect("first");
    assert_eq!(first.items, expected[..2]);
    assert_eq!(first.total, 5, "the account's identities only");
    let cursor = first.next_cursor.expect("more");
    assert_eq!(cursor, expected[1].cursor());
    // Unlinking a seen identity changes nothing ahead of the cursor; the total follows it.
    assert_eq!(
        unlink(&db, &store, ALICE, expected[0].id)
            .await
            .expect("unlink"),
        Unlink::Unlinked
    );
    let second = store
        .list_for_account(ALICE, PageLimit::new(2, u64::MAX), Some(&cursor))
        .await
        .expect("second");
    assert_eq!(second.items, expected[2..4]);
    assert_eq!(second.total, 4, "the cursor does not change the total");
    let third = store
        .list_for_account(
            ALICE,
            PageLimit::new(2, u64::MAX),
            second.next_cursor.as_ref(),
        )
        .await
        .expect("third");
    assert_eq!(third.items, expected[4..]);
    assert_eq!((third.total, third.next_cursor), (4, None));
    let all = store
        .list_for_account(ALICE, PageLimit::new(u64::MAX, u64::MAX), None)
        .await
        .expect("clamped");
    assert_eq!(all.items, expected[1..]);
    assert_eq!(MAX_IDENTITY_PAGE, 100);
    // Below 1 is 1.
    let one = store
        .list_for_account(ALICE, PageLimit::new(0, u64::MAX), None)
        .await
        .expect("at least one");
    assert_eq!(one.items, expected[1..2]);
    assert_eq!(one.next_cursor, Some(expected[1].cursor()));
    let none = store
        .list_for_account(CAROL, PageLimit::new(2, u64::MAX), None)
        .await
        .expect("no identities");
    assert_eq!(
        (none.items, none.total, none.next_cursor),
        (Vec::new(), 0, None)
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// The total and the page come from one snapshot: the listing is paused between its count and its
/// page read (`external_auth_identities.list.counted`) while another connection links an identity
/// to the account and commits; it is then in neither, and the page claims no next page. Without
/// the snapshot the page would show an identity the total did not count.
pub(super) async fn the_total_and_the_page_share_one_snapshot(backend: Backend) {
    let (database, db) = backend.open().await;
    if db.get_database_backend() == sea_orm::DatabaseBackend::Sqlite {
        // A WAL reader keeps its snapshot while another connection commits.
        db.execute_sql("PRAGMA journal_mode=WAL")
            .await
            .expect("wal");
    }
    let clock = SecondsClock::at(T0);
    let (store, _) = stores(&db, clock.clone()).await;
    let seeded = linked(&db, &store, ALICE, GITHUB, (ISSUER, "a1")).await;
    let writer = independent_connections(&database, 1)
        .await
        .pop()
        .expect("a writer");
    let (writing, _) = stores(&writer, clock.clone()).await;
    let accounts = accounts_of(&writer).await;

    let scenario = Scenario::new();
    let counted = scenario
        .arm("external_auth_identities.list.counted")
        .expect("arm");
    let reader = store.clone();
    let listing = scenario.spawn("list", async move {
        reader
            .list_for_account(ALICE, PageLimit::new(1, u64::MAX), None)
            .await
    });
    let paused = counted.reached().await.expect("paused after the count");
    clock.set(T0 + 1);
    let LinkOutcome::Linked(concurrent) = link_with(
        &writer,
        &accounts,
        &writing,
        ALICE,
        MIRROR,
        (ISSUER, "a2"),
        ProfileSnapshot::default(),
    )
    .await
    .expect("the concurrent link commits") else {
        panic!("a new link");
    };
    paused.release();
    let page = listing.join().await.expect("list task").expect("list");
    assert_eq!(page.total, 1, "the total predates the link");
    assert_eq!(page.items, vec![seeded], "the page predates it too");
    assert_eq!(page.next_cursor, None, "and claims no next page");
    let after = store
        .list_for_account(ALICE, PageLimit::new(2, u64::MAX), None)
        .await
        .expect("after");
    assert_eq!((after.total, after.items.last()), (2, Some(&concurrent)));
    writer.close().await.expect("close writer");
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
        .list_for_account(CAROL, PageLimit::new(u64::MAX, u64::MAX), None)
        .await
        .expect("first");
    assert_eq!(first.items.len(), 100);
    assert_eq!(first.items, expected[..100]);
    assert_eq!(first.total, 103);
    let cursor = first.next_cursor.expect("a cursor past the clamp");
    assert_eq!(cursor, expected[99].cursor());
    let rest = store
        .list_for_account(
            CAROL,
            PageLimit::new(MAX_IDENTITY_PAGE + 1, u64::MAX),
            Some(&cursor),
        )
        .await
        .expect("rest");
    assert_eq!(rest.items, expected[100..]);
    assert_eq!((rest.total, rest.next_cursor), (103, None));
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Account deletion removes the held account's identities only; provider deletion, in a
/// transaction holding no account, removes the provider's identities of every account.
pub(super) async fn deletes_replace_the_cascades(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = SecondsClock::at(T0);
    let (store, _) = stores(&db, clock.clone()).await;
    linked(&db, &store, ALICE, GITHUB, (ISSUER, "a1")).await;
    linked(&db, &store, ALICE, MIRROR, (ISSUER, "a2")).await;
    linked(&db, &store, BOB, GITHUB, (ISSUER, "b1")).await;
    let bob_mirror = linked(&db, &store, BOB, MIRROR, (ISSUER, "b2")).await;
    let accounts = accounts_of(&db).await;
    let removed: Outcome<u64> = with_transaction(&AuthConnection::new(&db), async |auth| {
        let held = hold(&accounts, auth, ALICE).await.advance::<Identity>();
        crate::external::store::delete_account_identities_in(held.auth())
            .await
            .map_err(ExternalAuthStoreError::Database)
    })
    .await;
    assert_eq!(removed.expect("delete account"), 2);
    assert_eq!(row_count(&db).await, 2);
    let removed: Outcome<u64> = with_transaction(&AuthConnection::new(&db), async |auth| {
        store
            .delete_for_provider_in(&auth.advance::<Identity>(), GITHUB)
            .await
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
