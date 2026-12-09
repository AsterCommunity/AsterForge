//! The session version, the rehash, and deleted accounts against every read.

use aster_forge_validation::login::LoginIdentifier;

use super::*;

/// A transaction that fails after the store wrote.
#[derive(Debug, thiserror::Error)]
enum LaterStep {
    #[error("store")]
    Store(#[from] AccountStoreError),
    #[error("transaction")]
    Transaction(#[from] aster_forge_db::DbError),
    #[error("a later step failed")]
    Failed,
}

fn login(text: &str) -> LoginIdentifier {
    LoginIdentifier::parse(text, &POLICY).expect("login")
}

/// "Sign out everywhere" advances the version in the held row and in `Held::account`, and ends
/// every session and first factor of the old version; a bump that rolls back changes nothing.
pub(super) async fn bumping_the_session_version_ends_sessions(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let session = session_of(&db, &alice, T0).await;
    let factor = FirstFactor::passkey(&alice, PasskeyVerification::UserVerified);

    let rolled_back = with_transaction(&AuthConnection::new(&db), async |auth| {
        let AccountLock::Held(mut held) = store.lock(auth, alice.id()).await? else {
            panic!("alice is live");
        };
        store.bump_session_version(&mut held).await?;
        Err::<(), _>(LaterStep::Failed)
    })
    .await;
    assert!(matches!(rolled_back, Err(LaterStep::Failed)));
    assert!(
        in_session(&db, &store, &session, Recency::Any)
            .await
            .is_some()
    );

    let (returned, held_version) = with_transaction(&AuthConnection::new(&db), async |auth| {
        let SessionLock::Held(held) = store.lock_session(auth, &session, Recency::Any).await?
        else {
            panic!("a live session");
        };
        let mut held = held.into_held().advance::<aster_forge_auth::stage::Token>();
        let returned = store.bump_session_version(&mut held).await?;
        Ok::<_, AccountStoreError>((returned, held.account().session_version()))
    })
    .await
    .expect("bump at a later stage");
    assert_eq!(returned.value(), 2);
    assert_eq!(held_version, returned, "the held row is updated");
    let current = store
        .find_in(&db, alice.id())
        .await
        .expect("find")
        .expect("alice");
    assert_eq!(current.session_version(), returned, "committed");
    assert_eq!(in_session(&db, &store, &session, Recency::Any).await, None);
    assert_eq!(signed_in(&db, &store, &factor).await, None);
    bump(&db, &store, alice.id()).await;
    assert_eq!(
        store
            .find_in(&db, alice.id())
            .await
            .expect("find")
            .expect("alice")
            .session_version()
            .value(),
        3,
        "never reused"
    );
    close(database, db).await;
}

/// A session version that cannot advance is refused, and nothing is written; the stored
/// maximum itself still reads.
pub(super) async fn an_exhausted_session_version_is_refused(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    execute(
        &db,
        &format!(
            "UPDATE {TABLE} SET session_version = {} WHERE id = {}",
            i64::MAX,
            alice.id()
        ),
    )
    .await;
    let outcome = with_transaction(&AuthConnection::new(&db), async |auth| {
        let AccountLock::Held(mut held) = store.lock(auth, alice.id()).await? else {
            panic!("alice is live");
        };
        store.bump_session_version(&mut held).await
    })
    .await;
    assert!(
        matches!(
            outcome,
            Err(AccountStoreError::SessionVersionExhausted { account }) if account == alice.id()
        ),
        "{outcome:?}"
    );
    assert_eq!(
        store
            .find_in(&db, alice.id())
            .await
            .expect("find")
            .expect("alice")
            .session_version()
            .value(),
        i64::MAX.unsigned_abs(),
    );
    close(database, db).await;
}

/// The rehash replaces the hash only while it is the one the login read, outside any
/// transaction: a stale login, a password changed meanwhile, an account without a password or a
/// deleted one write nothing.
pub(super) async fn the_rehash_compares_the_old_hash(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let stale = store
        .find_login_in(&db, &login("alice"))
        .await
        .expect("find")
        .expect("alice");
    let stronger = hash("pw").await;
    assert!(store.rehash(&stale, &stronger).await.expect("rehash"));
    assert_eq!(
        stored_hash(&db, alice.id()).await.as_deref(),
        Some(stronger.as_str())
    );
    let again = hash("pw").await;
    assert!(
        !store.rehash(&stale, &again).await.expect("rehash"),
        "the login read the replaced hash"
    );
    assert_eq!(
        stored_hash(&db, alice.id()).await.as_deref(),
        Some(stronger.as_str()),
        "not overwritten"
    );
    let current = store
        .find_login_in(&db, &login("alice@example.com"))
        .await
        .expect("find")
        .expect("alice");
    assert_eq!(
        store.find_in(&db, alice.id()).await.expect("find"),
        Some(alice.clone()),
        "sessions stay"
    );
    execute(
        &db,
        &format!(
            "UPDATE {TABLE} SET password_hash = NULL WHERE id = {}",
            alice.id()
        ),
    )
    .await;
    assert!(!store.rehash(&current, &again).await.expect("rehash"));
    let without = store
        .find_login_in(&db, &login("alice"))
        .await
        .expect("find")
        .expect("alice");
    assert!(!without.account().has_password());
    assert!(!store.rehash(&without, &again).await.expect("rehash"));
    assert_eq!(stored_hash(&db, alice.id()).await, None);

    let bob = create_with(
        &db,
        &store,
        "bobby",
        "bob@example.com",
        NewStanding::Assumed,
    )
    .await
    .account();
    let bobs = store
        .find_login_in(&db, &login("bobby"))
        .await
        .expect("find")
        .expect("bob");
    let before = stored_hash(&db, bob.id()).await;
    execute(
        &db,
        &format!(
            "UPDATE {TABLE} SET deleted_at = updated_at WHERE id = {}",
            bob.id()
        ),
    )
    .await;
    assert!(
        !store.rehash(&bobs, &again).await.expect("rehash"),
        "a deleted account keeps no hash of its own making"
    );
    assert_eq!(stored_hash(&db, bob.id()).await, before);
    close(database, db).await;
}

/// No lookup, lock or write sees a deleted account: it is unknown to each. Only `any_ever_in`
/// counts it, its username stays taken, and its address is free.
pub(super) async fn a_deleted_account_is_invisible_to_every_read(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    assert!(!store.any_ever_in(&db).await.expect("any"));
    let alice = alice(&db, &store).await;
    let session = session_of(&db, &alice, T0).await;
    let login_before = store
        .find_login_in(&db, &login("alice"))
        .await
        .expect("find")
        .expect("alice");
    mark_deleted(&db, alice.id()).await;

    assert_eq!(store.find_in(&db, alice.id()).await.expect("find"), None);
    assert_eq!(
        store
            .find_public_in(&db, alice.public_id())
            .await
            .expect("find"),
        None
    );
    for text in ["alice", "alice@example.com"] {
        assert!(
            store
                .find_login_in(&db, &login(text))
                .await
                .expect("find")
                .is_none(),
            "{text}"
        );
    }
    assert_eq!(locked(&db, &store, alice.id()).await, None);
    let deleted_version = aster_forge_auth::SessionVersion::new(2);
    assert_eq!(
        signed_in(
            &db,
            &store,
            &FirstFactor::from_mfa_flow(alice.id(), deleted_version)
        )
        .await,
        None,
        "not even at the version deletion moved to"
    );
    for recency in [Recency::Any, Recency::Recent] {
        assert_eq!(in_session(&db, &store, &session, recency).await, None);
    }
    assert!(
        !store
            .rehash(&login_before, &hash("pw").await)
            .await
            .expect("rehash")
    );
    assert!(
        store.any_ever_in(&db).await.expect("any"),
        "first-run setup is not offered again"
    );

    assert!(matches!(
        create_with(
            &db,
            &store,
            "alice",
            "new@example.com",
            NewStanding::Assumed
        )
        .await,
        Made::UsernameTaken
    ));
    let successor = create_with(
        &db,
        &store,
        "alicia",
        "alice@example.com",
        NewStanding::Assumed,
    )
    .await
    .account();
    assert_ne!(successor.id(), alice.id(), "ids are never reused");
    assert_eq!(
        store
            .find_login_in(&db, &login("alice@example.com"))
            .await
            .expect("find")
            .map(|found| found.account().id()),
        Some(successor.id()),
        "the address belongs to the new account"
    );
    close(database, db).await;
}

/// The rehash waits for a password change that holds the account, then sees the committed hash and
/// writes nothing: the new password is never undone. `PostgreSQL` and `MySQL` only, where the
/// conditional update waits on the row lock, seen in their lock-wait views.
#[cfg(feature = "database-container-tests")]
pub(super) async fn the_rehash_waits_for_a_password_change(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let stale = store
        .find_login_in(&db, &login("alice"))
        .await
        .expect("find")
        .expect("alice");
    let mut connections = independent_connections(&database, 2).await;
    let waiter = connections.pop().expect("waiter");
    let observed = Session::of(&waiter)
        .await
        .expect("session")
        .expect("not SQLite");
    let holder = connections.pop().expect("holder");
    let waiting = ready_store(&waiter, Arc::new(ManualClock::new(at(T0)))).await;
    let holding = aster_forge_db::transaction::begin(&holder)
        .await
        .expect("begin");
    holding
        .execute_sql(&format!(
            "UPDATE {TABLE} SET password_hash = 'changed' WHERE id = {}",
            alice.id()
        ))
        .await
        .expect("an uncommitted password change");
    let stronger = hash("pw").await;
    let mut rehashing = tokio::spawn(async move { waiting.rehash(&stale, &stronger).await });
    wait_for_lock_waiter(&db, &[observed], &mut rehashing, "the rehash waits").await;
    aster_forge_db::transaction::commit(holding)
        .await
        .expect("commit the change");
    assert!(
        !rehashing.await.expect("task").expect("rehash"),
        "the hash it read was replaced"
    );
    assert_eq!(
        stored_hash(&db, alice.id()).await.as_deref(),
        Some("changed")
    );
    holder.close().await.expect("close");
    waiter.close().await.expect("close");
    close(database, db).await;
}
