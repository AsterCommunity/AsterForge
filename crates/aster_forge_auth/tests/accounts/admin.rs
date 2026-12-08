//! `lock_for_admin` and `lock_deleted`: who acts on whom, and the lock a purge takes.

use aster_forge_auth::accounts::{Actor, AdminLock, DeletedLock};

use super::*;

/// What [`AccountStore::lock_for_admin`] found, outside the transaction.
#[derive(Debug, PartialEq, Eq)]
enum Admin {
    Held {
        target: Account,
        actor: Option<AccountId>,
        witness: AccountId,
    },
    SignInAgain,
    NotFound,
}

async fn administer(
    db: &DatabaseConnection,
    store: &AccountStore,
    by: &Actor<'_>,
    target: AccountId,
) -> Admin {
    with_transaction(&AuthConnection::new(db), async |auth| {
        Ok::<_, AccountStoreError>(match store.lock_for_admin(auth, by, target).await? {
            AdminLock::Held(held) => Admin::Held {
                target: held.target().clone(),
                actor: held.actor(),
                witness: held.auth().account(),
            },
            AdminLock::SignInAgain => Admin::SignInAgain,
            AdminLock::NotFound => Admin::NotFound,
        })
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
    let bob = create_with(
        &db,
        &store,
        "bobby",
        "bob@example.com",
        NewStanding::Assumed,
    )
    .await
    .account();
    let session = session_of(&alice, T0);
    let bobs = session_of(&bob, T0);
    let by_alice = Actor::Session(&session);
    let held = |target: &Account, actor| Admin::Held {
        target: target.clone(),
        actor,
        witness: target.id(),
    };
    assert_eq!(
        administer(&db, &store, &by_alice, bob.id()).await,
        held(&bob, Some(alice.id()))
    );
    assert_eq!(
        administer(&db, &store, &Actor::Offline, bob.id()).await,
        held(&bob, None)
    );
    assert_eq!(
        administer(&db, &store, &by_alice, alice.id()).await,
        held(&alice, Some(alice.id())),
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

/// The lock of a purge: a deleted account is held with what is left of it; a live or unknown id
/// is `NotDeleted`; a deleted row that still holds a live account's values is `CorruptRow`.
pub(super) async fn a_purge_locks_deleted_accounts_only(backend: Backend) {
    let (database, db, store, clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let purge = async |id: AccountId| {
        with_transaction(&AuthConnection::new(&db), async |auth| {
            store.lock_deleted(auth, id).await.map(|lock| match lock {
                DeletedLock::Held(held) => {
                    assert_eq!(held.auth().account(), id, "the witness names the row");
                    Some((held.account().clone(), held.locked_at()))
                }
                DeletedLock::NotDeleted => None,
            })
        })
        .await
    };
    assert_eq!(purge(alice.id()).await.expect("live"), None, "live");
    assert_eq!(
        purge(AccountId::new(alice.id().get() + 100))
            .await
            .expect("unknown"),
        None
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
    let bob = create_with(
        &db,
        &store,
        "bobby",
        "bob@example.com",
        NewStanding::Assumed,
    )
    .await
    .account();
    assert!(alice.id() < bob.id());
    let bobs = session_of(&bob, T0);
    let mut connections = independent_connections(&database, 3).await;
    let prober = connections.pop().expect("prober");
    let waiter = connections.pop().expect("waiter");
    let observed = Session::of(&waiter)
        .await
        .expect("session")
        .expect("not SQLite");
    let holder = connections.pop().expect("holder");
    let holding = aster_forge_db::transaction::begin(&holder)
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
    let probe = aster_forge_db::transaction::begin(&prober)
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
            actor: Some(bob.id()),
            witness: alice.id(),
        }
    );
    holder.close().await.expect("close");
    waiter.close().await.expect("close");
    prober.close().await.expect("close");
    close(database, db).await;
}
