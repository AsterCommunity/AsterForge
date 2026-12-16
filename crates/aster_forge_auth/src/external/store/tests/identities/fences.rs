//! The provider and found-identity fences, lock waits and interleavings of links and sign-ins, and rollback.

#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use super::*;

/// The provider fence: an identity signs in only through the provider it was linked through; a
/// second provider with the same namespace gets `ProviderMismatch` and writes nothing.
pub(super) async fn the_provider_fence(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = SecondsClock::at(T0);
    let (store, _) = stores(&db, clock.clone()).await;
    let identity = linked(&db, &store, ALICE, GITHUB, (ISSUER, "alice")).await;
    clock.set(T0 + 5);
    assert_eq!(
        sign_in(&db, &store, &identity, MIRROR, ProfileSnapshot::default())
            .await
            .expect("sign in"),
        SignIn::ProviderMismatch
    );
    assert_eq!(find(&store, (ISSUER, "alice")).await, Some(identity));
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A sign-in is fenced on the identity it found: after an unlink it is `NotLinked`, and so it is
/// after an unlink and a link of the same key to another account; an account cannot unlink
/// another account's identity.
pub(super) async fn a_sign_in_is_fenced_on_the_found_identity(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = SecondsClock::at(T0);
    let (store, _) = stores(&db, clock.clone()).await;
    let none = ProfileSnapshot::default();
    let found = linked(&db, &store, ALICE, GITHUB, (ISSUER, "alice")).await;
    assert_eq!(
        unlink(&db, &store, BOB, found.id).await.expect("bob"),
        Unlink::NotLinked
    );
    assert_eq!(
        unlink(&db, &store, ALICE, found.id).await.expect("unlink"),
        Unlink::Unlinked
    );
    assert_eq!(
        unlink(&db, &store, ALICE, found.id).await.expect("again"),
        Unlink::NotLinked
    );
    assert_eq!(
        sign_in(&db, &store, &found, GITHUB, none)
            .await
            .expect("sign in"),
        SignIn::NotLinked
    );
    let relinked = linked(&db, &store, BOB, GITHUB, (ISSUER, "alice")).await;
    assert_eq!(
        sign_in(&db, &store, &found, GITHUB, none)
            .await
            .expect("stale"),
        SignIn::NotLinked,
        "the key now belongs to another link"
    );
    assert!(matches!(
        sign_in(&db, &store, &relinked, GITHUB, none)
            .await
            .expect("current"),
        SignIn::Recorded(_)
    ));
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A sign-in waiting on an unlink that holds the row: once the unlink commits, the sign-in finds
/// nothing (`NotLinked`), on every backend. The unlink pauses after its delete with the row lock
/// held; on `PostgreSQL` and `MySQL` the sign-in is seen waiting for that lock.
pub(super) async fn a_sign_in_waits_for_an_unlink(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = SecondsClock::at(T0);
    let (store, _) = stores(&db, clock.clone()).await;
    let found = linked(&db, &store, ALICE, GITHUB, (ISSUER, "a")).await;
    let mut connections = racing_connections(&database, &db, 2).await;
    let (signer, unlinker) = (
        connections.pop().expect("one"),
        connections.pop().expect("two"),
    );
    let scenario = Scenario::new();
    let deleted = scenario
        .arm("external_auth_identities.unlink.deleted")
        .expect("arm");
    let unlinking = scenario.spawn("unlink", {
        let store = store.clone();
        async move { unlink(&unlinker, &store, ALICE, found.id).await }
    });
    let paused = deleted.reached().await.expect("unlink holds the row");
    let session = Session::of(&signer).await.unwrap();
    let mut signing = tokio::spawn({
        let (store, found) = (store.clone(), found.clone());
        async move { sign_in(&signer, &store, &found, GITHUB, ProfileSnapshot::default()).await }
    });
    // `SQLite` has no session to observe (its racing connections share the writer pool).
    if let Some(session) = session {
        wait_for_lock_waiter(&db, &[session], &mut signing, "sign-in waits").await;
    }
    paused.release();
    assert_eq!(
        unlinking.join().await.expect("join").expect("unlink"),
        Unlink::Unlinked
    );
    assert_eq!(
        signing.await.expect("task").expect("sign in"),
        SignIn::NotLinked
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// D1 (`PostgreSQL` and `MySQL`): a sign-in that waited for the identity's row lock records the
/// time after the wait. Another transaction holds the row; the clock reads `T0 + 1` while it is
/// held and `T0 + 9` after.
#[cfg(feature = "database-container-tests")]
pub(super) async fn a_sign_in_reads_the_clock_after_the_lock(backend: Backend) {
    let (database, db) = backend.open().await;
    let (store, _) = stores(&db, SecondsClock::at(T0)).await;
    let found = linked(&db, &store, ALICE, GITHUB, (ISSUER, "a")).await;
    // The waiter's store, built before anything holds a lock.
    let clock = Arc::new(LockAwareClock::new(T0 + 1, T0 + 9));
    let (waiting, _) = stores(&db, clock.clone()).await;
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
            "SELECT id FROM {TABLE} WHERE id = {} FOR UPDATE",
            found.id
        ))
        .await
        .expect("hold the row");
    let session = Session::of(&waiter).await.unwrap().expect("not SQLite");
    let mut signing = tokio::spawn({
        let (store, found) = (waiting, found.clone());
        async move { sign_in(&waiter, &store, &found, GITHUB, ProfileSnapshot::default()).await }
    });
    wait_for_lock_waiter(&db, &[session], &mut signing, "sign-in waits").await;
    clock.release();
    aster_forge_db::transaction::commit(holding)
        .await
        .expect("release the row");
    let SignIn::Recorded(signed) = signing.await.expect("task").expect("sign in") else {
        panic!("signs in");
    };
    assert_eq!(signed.last_login_at, Some(at(T0 + 9)));
    assert_eq!(clock.reads_while_held(), 0, "no clock read before the lock");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Eight accounts link one identity at once: exactly one `Linked`, every other
/// `IdentityTaken`, one row.
pub(super) async fn concurrent_links_of_one_identity(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = SecondsClock::at(T0);
    let (store, _) = stores(&db, clock.clone()).await;
    seed_accounts(&db, 100..=107).await.expect("accounts");
    let accounts = accounts_of(&db).await;
    let barrier = Arc::new(tokio::sync::Barrier::new(8));
    let tasks: Vec<_> = racing_connections(&database, &db, 8)
        .await
        .into_iter()
        .enumerate()
        .map(|(index, db)| {
            let (store, barrier, accounts) = (store.clone(), barrier.clone(), accounts.clone());
            tokio::spawn(async move {
                barrier.wait().await;
                let account = AccountId::new(100 + i64::try_from(index).expect("index"));
                link_with(
                    &db,
                    &accounts,
                    &store,
                    account,
                    GITHUB,
                    (ISSUER, "shared"),
                    ProfileSnapshot::default(),
                )
                .await
            })
        })
        .collect();
    let mut outcomes = Vec::new();
    for task in tasks {
        outcomes.push(task.await.expect("task").expect("every link decides"));
    }
    let linked = outcomes
        .iter()
        .filter(|outcome| matches!(outcome, LinkOutcome::Linked(_)))
        .count();
    let taken = outcomes
        .iter()
        .filter(|outcome| **outcome == LinkOutcome::IdentityTaken)
        .count();
    assert_eq!((linked, taken), (1, 7), "{outcomes:?}");
    assert_eq!(row_count(&db).await, 1);
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A link that waits on another's uncommitted insert of the same key reads the winner's row
/// after it commits: `IdentityTaken`, never a unique-violation error. The first link pauses
/// after its insert; on `PostgreSQL` and `MySQL` the second is seen waiting.
pub(super) async fn a_waiting_link_reads_the_winner(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = SecondsClock::at(T0);
    let (store, _) = stores(&db, clock.clone()).await;
    let mut connections = racing_connections(&database, &db, 2).await;
    let (second, first) = (
        connections.pop().expect("one"),
        connections.pop().expect("two"),
    );
    let accounts = accounts_of(&db).await;
    let scenario = Scenario::new();
    let inserted = scenario
        .arm("external_auth_identities.link.inserted")
        .expect("arm");
    let winner = scenario.spawn("first", {
        let (store, accounts) = (store.clone(), accounts.clone());
        async move {
            link_with(
                &first,
                &accounts,
                &store,
                ALICE,
                GITHUB,
                (ISSUER, "k"),
                ProfileSnapshot::default(),
            )
            .await
        }
    });
    let paused = inserted.reached().await.expect("first inserted");
    inserted.pass(1);
    let session = Session::of(&second).await.unwrap();
    let loser = scenario.spawn("second", {
        let store = store.clone();
        async move {
            link_with(
                &second,
                &accounts,
                &store,
                BOB,
                MIRROR,
                (ISSUER, "k"),
                ProfileSnapshot::default(),
            )
            .await
        }
    });
    // Joined in a task of its own, so the probe can poll it as the contender.
    let mut loser = tokio::spawn(loser.join());
    // `SQLite` has no session to observe (its racing connections share the writer pool).
    if let Some(session) = session {
        wait_for_lock_waiter(&db, &[session], &mut loser, "link waits").await;
    }
    paused.release();
    assert!(matches!(
        winner.join().await.expect("join").expect("first"),
        LinkOutcome::Linked(_)
    ));
    assert_eq!(
        loser.await.expect("task").expect("join").expect("second"),
        LinkOutcome::IdentityTaken
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A link whose callback fails afterwards rolls back with it.
pub(super) async fn a_link_rolls_back_with_the_transaction(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = SecondsClock::at(T0);
    let (store, _) = stores(&db, clock.clone()).await;
    let (namespace, subject) = (ns(ISSUER), sub("rolled"));
    let accounts = accounts_of(&db).await;
    let result: Outcome<()> = with_transaction(&AuthConnection::new(&db), async |auth| {
        let held = hold(&accounts, auth, ALICE).await.advance::<Identity>();
        let outcome = store
            .link_in(
                held.auth(),
                NewIdentity {
                    provider: GITHUB,
                    namespace: &namespace,
                    subject: &subject,
                    profile: ProfileSnapshot::default(),
                },
            )
            .await?;
        assert!(matches!(outcome, LinkOutcome::Linked(_)));
        Err(ExternalAuthStoreError::Clock(
            aster_forge_utils::time::TimestampProblem::AfterYear9999,
        ))
    })
    .await;
    assert!(matches!(result, Err(ExternalAuthStoreError::Clock(_))));
    assert_eq!(row_count(&db).await, 0);
    db.close().await.expect("close");
    database.cleanup().await;
}

// --- Reads and deletes ---------------------------------------------------------------------------
