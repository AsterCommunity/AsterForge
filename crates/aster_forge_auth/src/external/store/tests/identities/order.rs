//! The multi-row identity deletes against real servers (#543): an account's and a provider's
//! identities are deleted one primary key at a time in key order, so two of them over the same
//! rows queue instead of deadlocking.

#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use aster_forge_db::testing::lock_wait::short_lock_waits;

use super::*;

/// Deleting alice's identities (`a2`, then `a1`) and GitHub's (`b1`, then `a1`) share `a1`, the
/// highest id. While a holder has it, each delete takes its own lower row and then waits for
/// `a1`, and neither holds a row it does not delete: carol's `c1`, between them in key order,
/// locks at once from a third transaction (a statement that scanned the table, as `MySQL` does
/// for a predicate over a small table, would hold it). Once the holder is gone both finish,
/// without a deadlock, and only carol's identity is left. `PostgreSQL` and `MySQL` only: on
/// `SQLite` a held write lock blocks every writer.
pub(super) async fn identity_deletes_queue_in_key_order(backend: Backend) {
    let (database, db) = backend.open().await;
    let (store, _) = stores(&db, SecondsClock::at(T0)).await;
    linked(&db, &store, ALICE, MIRROR, (ISSUER, "a2")).await;
    linked(&db, &store, BOB, GITHUB, (ISSUER, "b1")).await;
    let carols = linked(&db, &store, CAROL, MIRROR, (ISSUER, "c1")).await;
    let shared = linked(&db, &store, ALICE, GITHUB, (ISSUER, "a1")).await;
    let accounts = accounts_of(&db).await;
    let mut connections = independent_connections(&database, 4).await;
    let (holder_db, account_db, provider_db, probe_db) = (
        connections.pop().expect("one"),
        connections.pop().expect("two"),
        connections.pop().expect("three"),
        connections.pop().expect("four"),
    );
    let holding = aster_forge_db::transaction::begin_write(&holder_db)
        .await
        .expect("begin");
    holding
        .execute_sql(&format!(
            "SELECT id FROM {TABLE} WHERE id = {} FOR UPDATE",
            shared.id
        ))
        .await
        .expect("hold the shared row");

    let account_session = Session::of(&account_db).await.unwrap().expect("not SQLite");
    let mut deleting_account = tokio::spawn(async move {
        let removed: Outcome<u64> =
            with_transaction(&AuthConnection::new(&account_db), async |auth| {
                let held = hold(&accounts, auth, ALICE).await.advance::<Identity>();
                crate::external::store::delete_account_identities_in(held.auth())
                    .await
                    .map_err(ExternalAuthStoreError::Database)
            })
            .await;
        account_db.close().await.expect("close");
        removed
    });
    wait_for_lock_waiter(
        &db,
        &[account_session],
        &mut deleting_account,
        "the account's delete waits for a1",
    )
    .await;
    let provider_session = Session::of(&provider_db)
        .await
        .unwrap()
        .expect("not SQLite");
    let mut deleting_provider = tokio::spawn({
        let store = store.clone();
        async move {
            let removed: Outcome<u64> =
                with_transaction(&AuthConnection::new(&provider_db), async |auth| {
                    store
                        .delete_for_provider_in(&auth.advance::<Identity>(), GITHUB)
                        .await
                })
                .await;
            provider_db.close().await.expect("close");
            removed
        }
    });
    wait_for_lock_waiter(
        &db,
        &[provider_session],
        &mut deleting_provider,
        "the provider's delete waits for a1",
    )
    .await;

    // Neither waiting delete holds a row it does not delete.
    short_lock_waits(&probe_db).await.expect("short lock waits");
    with_transaction(&probe_db, async |txn| {
        txn.execute_sql(&format!(
            "SELECT id FROM {TABLE} WHERE id = {} FOR UPDATE",
            carols.id
        ))
        .await
        .map_err(aster_forge_db::DbError::from)
    })
    .await
    .expect("c1 is free while both deletes wait");

    aster_forge_db::transaction::rollback(holding)
        .await
        .expect("release a1");
    let by_account = deleting_account.await.expect("task").expect("no deadlock");
    let by_provider = deleting_provider.await.expect("task").expect("no deadlock");
    assert_eq!(
        by_account + by_provider,
        3,
        "whichever ran first, a1, a2 and b1 are each deleted once"
    );
    assert_eq!(row_count(&db).await, 1, "carol's identity stays");
    probe_db.close().await.expect("close");
    holder_db.close().await.expect("close");
    db.close().await.expect("close");
    database.cleanup().await;
}
