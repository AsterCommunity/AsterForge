//! The administrative and purge locks deciding on what committed while they waited, and reading
//! the clock after both locks. `PostgreSQL` and `MySQL` only: the waits are seen in their lock-wait
//! views, and `SQLite` takes its writer lock before any read.
#![expect(
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use super::*;

/// An uncommitted change on `holder`, which keeps the rows it touched locked.
async fn uncommitted(holder: &DatabaseConnection, sql: &str) -> sea_orm::DatabaseTransaction {
    let txn = aster_forge_db::transaction::begin_write(holder)
        .await
        .expect("begin");
    txn.execute_sql(sql).await.expect("an uncommitted change");
    txn
}

/// A purge's lock waits for a deletion that has not committed, then holds the deleted account.
pub(crate) async fn a_deletion_that_commits_while_the_purge_waits_is_held(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let mut connections = independent_connections(&database, 2).await;
    let waiter = connections.pop().expect("waiter");
    let observed = Session::of(&waiter)
        .await
        .expect("session")
        .expect("not SQLite");
    let holder = connections.pop().expect("holder");
    let deleting = uncommitted(
        &holder,
        &format!(
            "UPDATE {TABLE} SET deleted_at = updated_at, email = NULL, email_standing = NULL, \
             email_proven_at = NULL, pending_email = NULL, password_hash = NULL, \
             status = 'disabled', session_version = session_version + 1 WHERE id = {}",
            alice.id()
        ),
    )
    .await;
    let mut purging = tokio::spawn({
        let (store, waiter, id) = (store.clone(), waiter.clone(), alice.id());
        async move {
            with_transaction(&AuthConnection::new(&waiter), async |auth| {
                store
                    .lock_deleted_for_admin(auth, &Actor::Offline, id, Recency::Any)
                    .await
                    .map(|lock| match lock {
                        DeletedAdminLock::Held(held) => Some(held.target().id()),
                        DeletedAdminLock::NotDeleted | DeletedAdminLock::SignInAgain => None,
                    })
            })
            .await
        }
    });
    wait_for_lock_waiter(&db, &[observed], &mut purging, "the purge waits").await;
    aster_forge_db::transaction::commit(deleting)
        .await
        .expect("commit the deletion");
    assert_eq!(
        purging.await.expect("task").expect("lock deleted"),
        Some(alice.id()),
        "decided on the committed deletion"
    );
    holder.close().await.expect("close");
    waiter.close().await.expect("close");
    close(database, db).await;
}

/// The administrator (the higher id) waits for the target's row; meanwhile the administrator's
/// sessions end in the transaction that holds it. Once that commits, the administrator's own lock
/// reads the committed version: `SignInAgain`.
pub(crate) async fn an_administrator_whose_sessions_end_while_waiting_signs_in_again(
    backend: Backend,
) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let bob = create_with(&db, &store, "bobby", "bob@example.com")
        .await
        .account();
    assert!(alice.id() < bob.id());
    let admin = session_of(&db, &bob, T0).await;
    let mut connections = independent_connections(&database, 2).await;
    let waiter = connections.pop().expect("waiter");
    let observed = Session::of(&waiter)
        .await
        .expect("session")
        .expect("not SQLite");
    let holder = connections.pop().expect("holder");
    let holding = uncommitted(
        &holder,
        &format!(
            "SELECT id FROM {TABLE} WHERE id = {} FOR UPDATE",
            alice.id()
        ),
    )
    .await;
    holding
        .execute_sql(&format!(
            "UPDATE {TABLE} SET session_version = session_version + 1 WHERE id = {}",
            bob.id()
        ))
        .await
        .expect("end the administrator's sessions");
    let mut acting = tokio::spawn({
        let (store, waiter, target) = (store.clone(), waiter.clone(), alice.id());
        async move { administer(&waiter, &store, &Actor::Session(&admin), target).await }
    });
    wait_for_lock_waiter(&db, &[observed], &mut acting, "the administrator waits").await;
    aster_forge_db::transaction::commit(holding)
        .await
        .expect("commit");
    assert_eq!(acting.await.expect("task"), Admin::SignInAgain);
    holder.close().await.expect("close");
    waiter.close().await.expect("close");
    close(database, db).await;
}

/// The administrative lock's clock is read after both locks: with the administrator's own row
/// (the higher id, locked second) held elsewhere, the lock waits for it, and `locked_at` is the
/// reading after the wait.
pub(crate) async fn the_administrator_reads_the_clock_after_both_locks(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let bob = create_with(&db, &store, "bobby", "bob@example.com")
        .await
        .account();
    let admin = session_of(&db, &bob, T0).await;
    let clock = Arc::new(LockAwareClock::new(T0 + 1, T0 + 9));
    let waiting = ready_store(&db, clock.clone()).await;
    let mut connections = independent_connections(&database, 2).await;
    let waiter = connections.pop().expect("waiter");
    let observed = Session::of(&waiter)
        .await
        .expect("session")
        .expect("not SQLite");
    let holder = connections.pop().expect("holder");
    let holding = uncommitted(
        &holder,
        &format!("SELECT id FROM {TABLE} WHERE id = {} FOR UPDATE", bob.id()),
    )
    .await;
    let mut acting = tokio::spawn({
        let (waiter, target) = (waiter.clone(), alice.id());
        async move {
            with_transaction(&AuthConnection::new(&waiter), async |auth| {
                let lock = waiting
                    .lock_for_admin(auth, &Actor::Session(&admin), target, Recency::Any)
                    .await?;
                Ok::<_, AccountStoreError>(match lock {
                    AdminLock::Held(held) => Some(held.locked_at()),
                    _ => None,
                })
            })
            .await
        }
    });
    wait_for_lock_waiter(&db, &[observed], &mut acting, "the second lock waits").await;
    clock.release();
    aster_forge_db::transaction::commit(holding)
        .await
        .expect("release");
    assert_eq!(
        acting.await.expect("task").expect("lock for admin"),
        Some(at(T0 + 9)),
        "the reading after both locks"
    );
    holder.close().await.expect("close");
    waiter.close().await.expect("close");
    close(database, db).await;
}
