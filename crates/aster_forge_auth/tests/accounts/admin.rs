//! `lock_for_admin` and `lock_deleted`: who acts on whom, and the lock a purge takes.

use aster_forge_auth::accounts::DeletedLock;
use aster_forge_auth::sessions::{Actor, AdminLock};
#[cfg(feature = "database-container-tests")]
pub(super) use waits::{
    a_deletion_that_commits_while_the_purge_waits_is_held,
    an_administrator_whose_sessions_end_while_waiting_signs_in_again,
    the_administrator_reads_the_clock_after_both_locks,
};

#[cfg(feature = "database-container-tests")]
#[path = "admin/waits.rs"]
mod waits;

use super::*;

/// What [`AccountStore::lock_for_admin`] found, outside the transaction.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Admin {
    Held { target: Account, witness: AccountId },
    SignInAgain,
    NotFound,
}

/// [`AccountStore::lock_for_admin`] with any sign-in, in its own transaction.
pub(super) async fn administer(
    db: &DatabaseConnection,
    store: &AccountStore,
    by: &Actor<'_>,
    target: AccountId,
) -> Admin {
    administer_with(db, store, by, target, Recency::Any).await
}

/// [`AccountStore::lock_for_admin`] asking for `recency`, in its own transaction.
pub(super) async fn administer_with(
    db: &DatabaseConnection,
    store: &AccountStore,
    by: &Actor<'_>,
    target: AccountId,
    recency: Recency,
) -> Admin {
    with_transaction(&AuthConnection::new(db), async |auth| {
        Ok::<_, AccountStoreError>(
            match store.lock_for_admin(auth, by, target, recency).await? {
                AdminLock::Held(held) => Admin::Held {
                    target: held.target().clone(),
                    witness: held.auth().account(),
                },
                AdminLock::SignInAgain => Admin::SignInAgain,
                AdminLock::NotFound => Admin::NotFound,
            },
        )
    })
    .await
    .expect("lock for admin")
}

/// The target is held and named by the witness, live accounts only (a disabled one too); the
/// actor's session is judged under its lock before the target is looked at; the command line acts
/// without an account; an administrator may act on their own account.
pub(super) async fn an_administrator_is_judged_and_the_target_held(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let bob = create_with(&db, &store, "bobby", "bob@example.com")
        .await
        .account();
    let session = session_of(&db, &alice, T0).await;
    let bobs = session_of(&db, &bob, T0).await;
    let by_alice = Actor::Session(&session);
    // Who acts is what the product's hook is told: `admin_asked` in the flows' tests.
    let held = |target: &Account| Admin::Held {
        target: target.clone(),
        witness: target.id(),
    };
    assert_eq!(
        administer(&db, &store, &by_alice, bob.id()).await,
        held(&bob)
    );
    assert_eq!(
        administer(&db, &store, &Actor::Offline, bob.id()).await,
        held(&bob)
    );
    assert_eq!(
        administer(&db, &store, &by_alice, alice.id()).await,
        held(&alice),
        "oneself, locked once"
    );
    let unknown = AccountId::new(bob.id().get() + 100);
    assert_eq!(
        administer(&db, &store, &by_alice, unknown).await,
        Admin::NotFound
    );

    execute(
        &db,
        &format!(
            "UPDATE {TABLE} SET status = 'disabled' WHERE id = {}",
            bob.id()
        ),
    )
    .await;
    let Admin::Held { target, .. } = administer(&db, &store, &Actor::Offline, bob.id()).await
    else {
        panic!("a disabled account is administered");
    };
    assert_eq!(
        target.status(),
        aster_forge_auth::accounts::AccountStatus::Disabled
    );
    assert_eq!(
        administer(&db, &store, &Actor::Session(&bobs), alice.id()).await,
        Admin::SignInAgain,
        "a disabled administrator acts no more"
    );

    mark_deleted(&db, bob.id()).await;
    assert_eq!(
        administer(&db, &store, &by_alice, bob.id()).await,
        Admin::NotFound,
        "deleted"
    );
    bump(&db, &store, alice.id()).await;
    assert_eq!(
        administer(&db, &store, &by_alice, unknown).await,
        Admin::SignInAgain,
        "the actor is judged first: an ended session learns nothing about the target"
    );
    close(database, db).await;
}

/// The lock of a purge: a deleted account is held with what is left of it; a live account is
/// `Live` and an unknown id `Gone`; a deleted row that still holds a live account's values is
/// `CorruptRow`.
pub(super) async fn a_purge_locks_deleted_accounts_only(backend: Backend) {
    let (database, db, store, clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let answer = async |id: AccountId| {
        with_transaction(&AuthConnection::new(&db), async |auth| {
            store.lock_deleted(auth, id).await.map(|lock| match lock {
                DeletedLock::Held(_) => "held",
                DeletedLock::Live => "live",
                DeletedLock::Gone => "gone",
            })
        })
        .await
    };
    let purge = async |id: AccountId| {
        with_transaction(&AuthConnection::new(&db), async |auth| {
            store.lock_deleted(auth, id).await.map(|lock| match lock {
                DeletedLock::Held(held) => {
                    assert_eq!(held.auth().account(), id, "the witness names the row");
                    Some((held.account().clone(), held.locked_at()))
                }
                DeletedLock::Live | DeletedLock::Gone => None,
            })
        })
        .await
    };
    assert_eq!(answer(alice.id()).await.expect("live"), "live");
    assert_eq!(
        answer(AccountId::new(alice.id().get() + 100))
            .await
            .expect("unknown"),
        "gone"
    );

    mark_deleted(&db, alice.id()).await;
    clock.set(at(T0 + 9));
    let (deleted, locked_at) = purge(alice.id()).await.expect("deleted").expect("held");
    assert_eq!(deleted.id(), alice.id());
    assert_eq!(deleted.public_id(), alice.public_id());
    assert_eq!(deleted.username(), "alice", "the name stays taken");
    assert_eq!(deleted.created_at(), alice.created_at());
    assert_eq!(locked_at, at(T0 + 9), "the clock is read at the lock");
    assert!(
        !format!("{deleted:?}").contains("alice"),
        "Debug hides the name"
    );

    for (assignment, column) in [
        ("email = 'alice@example.com'", "email"),
        ("email_standing = 'assumed'", "email_standing"),
        ("password_hash = 'hash'", "password_hash"),
        ("status = 'active'", "status"),
    ] {
        execute(
            &db,
            &format!("UPDATE {TABLE} SET {assignment} WHERE id = {}", alice.id()),
        )
        .await;
        match purge(alice.id()).await {
            Err(AccountStoreError::CorruptRow {
                account,
                column: found,
            }) => assert_eq!((account, found), (alice.id(), column)),
            other => panic!("expected a corrupt {column}, got {other:?}"),
        }
        mark_deleted(&db, alice.id()).await;
    }
    close(database, db).await;
}

/// `lock_for_admin` locks the lower id first, whichever account acts: with the lower id held
/// elsewhere, an administrator with the higher id waits for it and has not yet locked their own
/// row, which another transaction can still take at once. Two administrators acting on each other
/// therefore queue instead of deadlocking. `PostgreSQL` and `MySQL` only (lock-wait views,
/// `NOWAIT`).
#[cfg(feature = "database-container-tests")]
pub(super) async fn administrators_lock_in_ascending_id_order(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let bob = create_with(&db, &store, "bobby", "bob@example.com")
        .await
        .account();
    assert!(alice.id() < bob.id());
    let bobs = session_of(&db, &bob, T0).await;
    let mut connections = independent_connections(&database, 3).await;
    let prober = connections.pop().expect("prober");
    let waiter = connections.pop().expect("waiter");
    let observed = Session::of(&waiter)
        .await
        .expect("session")
        .expect("not SQLite");
    let holder = connections.pop().expect("holder");
    let holding = aster_forge_db::transaction::begin_write(&holder)
        .await
        .expect("begin");
    holding
        .execute_sql(&format!(
            "SELECT id FROM {TABLE} WHERE id = {} FOR UPDATE",
            alice.id()
        ))
        .await
        .expect("hold the lower id");
    let target = alice.id();
    let mut acting = tokio::spawn({
        let (store, waiter) = (store.clone(), waiter.clone());
        async move { administer(&waiter, &store, &Actor::Session(&bobs), target).await }
    });
    wait_for_lock_waiter(&db, &[observed], &mut acting, "the administrator waits").await;
    let probe = aster_forge_db::transaction::begin_write(&prober)
        .await
        .expect("begin");
    probe
        .execute_sql(&format!(
            "SELECT id FROM {TABLE} WHERE id = {} FOR UPDATE NOWAIT",
            bob.id()
        ))
        .await
        .expect("the actor's own row is not locked yet");
    aster_forge_db::transaction::rollback(probe)
        .await
        .expect("release the probe");
    aster_forge_db::transaction::commit(holding)
        .await
        .expect("release the lower id");
    assert_eq!(
        acting.await.expect("task"),
        Admin::Held {
            target: alice.clone(),
            witness: alice.id(),
        }
    );
    holder.close().await.expect("close");
    waiter.close().await.expect("close");
    prober.close().await.expect("close");
    close(database, db).await;
}

/// An administrator's lock moves through the stages and ends the target's sessions, as every
/// administrative write goes: the target's sessions and first factors then count no more, the
/// administrator's own still do, and a rollback changes nothing.
pub(super) async fn an_administrator_ends_another_accounts_sessions(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let bob = create_with(&db, &store, "bobby", "bob@example.com")
        .await
        .account();
    let (admin, bobs) = (
        session_of(&db, &alice, T0).await,
        session_of(&db, &bob, T0).await,
    );
    let by_alice = Actor::Session(&admin);
    let end = async |commit: bool| {
        with_transaction(&AuthConnection::new(&db), async |auth| {
            let AdminLock::Held(held) = store
                .lock_for_admin(auth, &by_alice, bob.id(), Recency::Any)
                .await?
            else {
                panic!("held");
            };
            let mut token = held.advance::<aster_forge_auth::stage::Token>();
            let version = store.bump_session_version(&mut token).await?;
            assert_eq!(
                token.target().session_version(),
                version,
                "the held row follows"
            );
            assert_eq!(token.auth().account(), bob.id());
            if commit {
                Ok(version)
            } else {
                Err(AccountStoreError::SessionVersionExhausted { account: bob.id() })
            }
        })
        .await
    };
    assert!(end(false).await.is_err());
    assert!(
        in_session(&db, &store, &bobs, Recency::Any).await.is_some(),
        "rolled back"
    );
    assert_eq!(end(true).await.expect("ended").value(), 2);
    assert_eq!(
        in_session(&db, &store, &bobs, Recency::Any).await,
        None,
        "the target signs in again"
    );
    assert_eq!(
        signed_in(
            &db,
            &store,
            &FirstFactor::passkey(&bob, PasskeyVerification::UserVerified)
        )
        .await,
        None
    );
    assert!(
        in_session(&db, &store, &admin, Recency::Any)
            .await
            .is_some(),
        "the administrator's own session stays"
    );
    close(database, db).await;
}

/// `lock_for_admin` asks for the actor's sign-in to be `recency`, on the clock read after both
/// locks: an hour-old session is held for `Any` and asked to sign in again for `Recent`; the
/// command line has no sign-in and is held either way.
pub(super) async fn an_administrator_may_need_a_recent_sign_in(backend: Backend) {
    let (database, db, store, clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let bob = create_with(&db, &store, "bobby", "bob@example.com")
        .await
        .account();
    let admin = session_of(&db, &alice, T0).await;
    let by_alice = Actor::Session(&admin);
    clock.set(at(T0 + 600));
    assert!(matches!(
        administer_with(&db, &store, &by_alice, bob.id(), Recency::Recent).await,
        Admin::Held { .. }
    ));
    clock.set(at(T0 + 3_600));
    assert!(matches!(
        administer_with(&db, &store, &by_alice, bob.id(), Recency::Any).await,
        Admin::Held { .. }
    ));
    assert_eq!(
        administer_with(&db, &store, &by_alice, bob.id(), Recency::Recent).await,
        Admin::SignInAgain
    );
    assert!(matches!(
        administer_with(&db, &store, &Actor::Offline, bob.id(), Recency::Recent).await,
        Admin::Held { .. }
    ));
    close(database, db).await;
}
