//! Revocation, expired-token deletion and database error text.

use super::*;

/// `revoke_in` removes one purpose's token and says whether it was live; `delete_account_in`
/// removes every token of the held account and no other.
pub(super) async fn revocation_removes_tokens(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let reset = issue_link(&db, &store, ALICE, &RESET, None).await;
    issue_link(&db, &store, ALICE, &EMAIL_CHANGE, None).await;
    issue_link(&db, &store, ALICE, &EMAIL_CODE, None).await;
    let bob = issue_link(&db, &store, BOB, &RESET, None).await;

    let revoked = as_account!(&db, ALICE, |subject, token| store
        .revoke_in(token, &RESET, &subject))
    .expect("revoke");
    assert!(revoked, "a live token was revoked");
    assert!(
        store
            .find_link(&RESET, reset.secret())
            .await
            .expect("find")
            .is_none()
    );
    let again = as_account!(&db, ALICE, |subject, token| store
        .revoke_in(token, &RESET, &subject))
    .expect("revoke");
    assert!(!again, "nothing left to revoke");
    assert!(
        confirm_link(&db, &store, &RESET, bob.secret().expose())
            .await
            .is_some()
    );
    let spent = as_account!(&db, BOB, |subject, token| store
        .revoke_in(token, &RESET, &subject))
    .expect("revoke");
    assert!(!spent, "a consumed token is not live");

    let removed = as_account!(&db, ALICE, |_subject, token| store.delete_account_in(token))
        .expect("delete account");
    assert_eq!(
        removed, 2,
        "the email change and email code purposes' links"
    );
    assert_eq!(
        row_count(&db).await,
        0,
        "Bob's consumed row went with revoke_in"
    );
    issue_link(&db, &store, BOB, &RESET, None).await;
    // Account 70's encoded subject starts with Alice's ("account:7").
    issue_link(&db, &store, AccountId::new(70), &RESET, None).await;
    let removed = as_account!(&db, ALICE, |_subject, token| store.delete_account_in(token))
        .expect("delete account");
    assert_eq!(removed, 0);
    assert_eq!(row_count(&db).await, 2, "the other accounts' tokens stay");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// `delete_expired` deletes at most `limit` expired rows, oldest first, across its batches of
/// 256, and never a live one.
pub(super) async fn delete_expired_honours_the_limit(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    // 260 expired tokens (one per flow subject, issued a second apart) and one live one.
    let flow_of = |index: u16| {
        let mut digest = [0_u8; 32];
        digest[..2].copy_from_slice(&index.to_be_bytes());
        VerificationSubject::flow(&digest)
    };
    for index in 0..260 {
        let flow = flow_of(index);
        anonymous!(&db, |token| mail_link(
            &store,
            &token,
            &RESET,
            &flow,
            None,
            ttl(10)
        ))
        .expect("issue");
        clock.advance(1);
    }
    let live = issue_link(&db, &store, ALICE, &RESET, None).await;
    clock.set(T0 + 260 + 9);
    let limit = |n| NonZeroU32::new(n).expect("limit");
    assert_eq!(store.delete_expired(limit(2)).await.expect("delete"), 2);
    // The two oldest went: the third flow's token is the oldest left.
    let oldest_left = flow_of(2);
    let pending = db
        .query_one_raw(Statement::from_string(
            db.get_database_backend(),
            format!(
                "SELECT subject FROM {TABLE} WHERE subject <> '{}' ORDER BY expires_at LIMIT 1",
                account_subject(&db, ALICE).await.as_str()
            ),
        ))
        .await
        .expect("oldest")
        .expect("row")
        .try_get_by_index::<String>(0)
        .expect("subject");
    assert_eq!(pending, oldest_left.as_str());
    assert_eq!(
        store.delete_expired(limit(257)).await.expect("delete"),
        257,
        "more than one batch"
    );
    assert_eq!(
        store.delete_expired(limit(1000)).await.expect("delete"),
        1,
        "the last expired row; the live one stays"
    );
    assert_eq!(row_count(&db).await, 1);
    assert!(
        store
            .find_link(&RESET, live.secret())
            .await
            .expect("find")
            .is_some()
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A token re-issued between `delete_expired`'s select and its delete survives, even when the
/// re-issuing instance's clock lags the deleter's by more than the lifetime (so the new expiry is
/// also past by the deleter's clock): the delete matches the issue it selected, not the time.
pub(super) async fn delete_expired_spares_a_re_issue_from_a_lagging_clock(backend: Backend) {
    let (database, db) = backend.open().await;
    let issuer_clock = ManualClock::at(T0);
    let store = ready_store(&db, issuer_clock.clone()).await;
    let deleter_store = ready_store(&db, ManualClock::at(T0 + 20)).await;
    let db_ref = &db;
    let flow = VerificationSubject::flow(&[0x5e; 32]);
    let issue = || {
        let (store, flow) = (store.clone(), flow.clone());
        async move {
            anonymous!(db_ref, |token| mail_link(
                &store,
                &token,
                &RESET,
                &flow,
                None,
                ttl(10)
            ))
            .expect("issue")
        }
    };
    issue().await;
    let scenario = Scenario::new();
    let selected = scenario
        .arm("verification_cleanup.expired_selected")
        .expect("arm");
    let deleter = scenario.spawn("deleter", async move {
        deleter_store.delete_expired(NonZeroU32::MIN).await
    });
    let paused = selected
        .reached()
        .await
        .expect("the deleter selected the expired token");
    // Another instance, its clock 15 s behind: the new link expires at T0 + 15, before the
    // deleter's T0 + 20, but it is live where it was issued.
    issuer_clock.set(T0 + 5);
    let reissued = issue().await;
    paused.release();
    assert_eq!(
        deleter.join().await.expect("deleter").expect("delete"),
        0,
        "the selected issue was superseded"
    );
    assert!(
        store
            .find_link(&RESET, reissued.secret())
            .await
            .expect("find")
            .is_some(),
        "the re-issued link survives"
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
    let secret = LinkSecret::parse(&"A".repeat(43)).expect("secret");
    let error = store
        .find_link(&RESET, &secret)
        .await
        .expect_err("no table");
    assert_eq!(
        error.to_string(),
        "the verification token database operation failed"
    );
    let source = std::error::Error::source(&error).expect("source");
    assert!(source.downcast_ref::<aster_forge_db::DbError>().is_some());
    db.close().await.expect("close");
    database.cleanup().await;
}

/// An account's deletion (`delete_account_in`), its transaction still open, holds no other
/// account's tokens: on `PostgreSQL` and `MySQL`, with short lock waits, the other account's
/// first link doesn't wait for it, whether its subject sorts after the deleted account's
/// (`account:8` after `account:7`) or before. The tokens go one full key at a time in key order
/// (#543), so on `MySQL` no scan of the key's first column locks the gap beside them.
#[cfg(feature = "database-container-tests")]
pub(super) async fn an_account_deletion_holds_no_other_accounts_tokens(backend: Backend) {
    deletion_beside(backend, ALICE, BOB).await;
    deletion_beside(backend, BOB, ALICE).await;
}

/// `holding` deletes its tokens and keeps its transaction open while `other` is mailed its first
/// link: `other`'s issue must not wait.
#[cfg(feature = "database-container-tests")]
async fn deletion_beside(backend: Backend, holding: AccountId, other: AccountId) {
    let (database, db) = backend.open().await;
    let store = ready_store(&db, ManualClock::at(T0)).await;
    issue_link(&db, &store, holding, &RESET, None).await;
    issue_link(&db, &store, holding, &EMAIL_CHANGE, None).await;
    let mut connections = independent_connections(&database, 2).await;
    let contender = connections.pop().expect("contender");
    let holder = connections.pop().expect("holder");
    aster_forge_db::testing::lock_wait::short_lock_waits(&contender)
        .await
        .expect("short lock waits");
    let (deleted, deleted_rx) = tokio::sync::oneshot::channel();
    let (release, released) = tokio::sync::oneshot::channel::<()>();
    let holdings = async {
        as_account!(&holder, holding, |_subject, token| async {
            let removed = store.delete_account_in(token).await?;
            deleted.send(()).expect("the contender waits for it");
            released.await.expect("released");
            Ok::<_, VerificationStoreError>(removed)
        })
    };
    let others = async {
        deleted_rx
            .await
            .expect("the holding account deleted its tokens");
        // Decide with the holding transaction open, assert after it ended.
        let others = as_account!(&contender, other, |subject, token| mail_link(
            &store,
            token,
            &RESET,
            &subject,
            None,
            ttl(600)
        ));
        release.send(()).expect("the holding transaction waits");
        others
    };
    let (holdings, others) = tokio::join!(holdings, others);
    assert_eq!(holdings.expect("the deletion commits"), 2);
    let others = others.unwrap_or_else(|error| {
        panic!("account {other}'s link waited for account {holding}'s open deletion: {error:?}")
    });
    assert!(!others.is_repeat(), "a new link");
    contender.close().await.expect("close");
    holder.close().await.expect("close");
    db.close().await.expect("close");
    database.cleanup().await;
}
