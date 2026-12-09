//! `lock`, `lock_first_factor` and `lock_session`: what each decides on the row it locked.

use super::*;

/// `lock` holds live accounts only, returns the row as read under the lock and the clock read
/// after it, and names the row in the witness.
pub(super) async fn a_lock_finds_live_accounts_only(backend: Backend) {
    let (database, db, store, clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    clock.set(at(T0 + 42));
    let (account, witness, locked_at) = with_transaction(&AuthConnection::new(&db), async |auth| {
        let AccountLock::Held(held) = store.lock(auth, alice.id()).await? else {
            panic!("alice is live");
        };
        Ok::<_, AccountStoreError>((
            held.account().clone(),
            held.auth().account(),
            held.locked_at(),
        ))
    })
    .await
    .expect("lock");
    assert_eq!(account, alice);
    assert_eq!(witness, alice.id());
    assert_eq!(locked_at, at(T0 + 42), "the clock is read at the lock");
    assert_eq!(
        locked(&db, &store, AccountId::new(alice.id().get() + 1)).await,
        None
    );
    let disabled = create_with(
        &db,
        &store,
        "frank",
        "frank@example.com",
        NewStanding::Assumed,
    )
    .await
    .account();
    execute(
        &db,
        &format!(
            "UPDATE {TABLE} SET status = 'disabled' WHERE id = {}",
            disabled.id()
        ),
    )
    .await;
    assert_eq!(
        locked(&db, &store, disabled.id())
            .await
            .map(|account| account.status()),
        Some(aster_forge_auth::accounts::AccountStatus::Disabled),
        "a disabled account is live: an administrator may still lock it"
    );
    mark_deleted(&db, alice.id()).await;
    assert_eq!(locked(&db, &store, alice.id()).await, None, "deleted");
    close(database, db).await;
}

/// A first factor issues a session only while the account may sign in and its session version
/// is still the one the factor passed at.
pub(super) async fn a_first_factor_counts_only_at_its_version(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let passkey = FirstFactor::passkey(&alice, PasskeyVerification::UserVerified);
    assert_eq!(passkey.account(), alice.id());
    assert_eq!(passkey.session_version(), alice.session_version());
    assert_eq!(signed_in(&db, &store, &passkey).await, Some(alice.clone()));
    let from_flow = FirstFactor::from_mfa_flow(alice.id(), alice.session_version());
    assert_eq!(
        (from_flow.account(), from_flow.session_version()),
        (passkey.account(), passkey.session_version()),
        "the same account and version, recorded in a flow row"
    );
    assert_ne!(from_flow, passkey, "but awaiting its second factor");
    assert!(signed_in(&db, &store, &from_flow).await.is_some());

    bump(&db, &store, alice.id()).await;
    assert_eq!(
        signed_in(&db, &store, &passkey).await,
        None,
        "sessions were ended after the factor passed"
    );
    let current = store
        .find_in(&db, alice.id())
        .await
        .expect("find")
        .expect("alice");
    assert!(
        signed_in(
            &db,
            &store,
            &FirstFactor::passkey(&current, PasskeyVerification::UserVerified)
        )
        .await
        .is_some()
    );

    let pending = create_with(
        &db,
        &store,
        "grace",
        "grace@example.com",
        NewStanding::AwaitingActivation,
    )
    .await
    .account();
    assert_eq!(
        signed_in(
            &db,
            &store,
            &FirstFactor::passkey(&pending, PasskeyVerification::UserVerified)
        )
        .await,
        None,
        "awaiting activation"
    );
    execute(
        &db,
        &format!(
            "UPDATE {TABLE} SET email_standing = 'awaiting_claim' WHERE id = {}",
            pending.id()
        ),
    )
    .await;
    assert_eq!(
        signed_in(
            &db,
            &store,
            &FirstFactor::passkey(&pending, PasskeyVerification::UserVerified)
        )
        .await,
        None,
        "awaiting a claim"
    );
    for (standing, proven_at) in [("unchecked", "NULL"), ("proven", "created_at")] {
        execute(
            &db,
            &format!(
                "UPDATE {TABLE} SET email_standing = '{standing}', email_proven_at = {proven_at} \
                 WHERE id = {}",
                pending.id()
            ),
        )
        .await;
        assert!(
            signed_in(
                &db,
                &store,
                &FirstFactor::passkey(&pending, PasskeyVerification::UserVerified)
            )
            .await
            .is_some(),
            "{standing} may sign in"
        );
    }
    execute(
        &db,
        &format!(
            "UPDATE {TABLE} SET status = 'disabled' WHERE id = {}",
            current.id()
        ),
    )
    .await;
    assert_eq!(
        signed_in(
            &db,
            &store,
            &FirstFactor::passkey(&current, PasskeyVerification::UserVerified)
        )
        .await,
        None,
        "disabled"
    );
    close(database, db).await;
}

/// The session is judged under the lock: its version, whether the account may still sign in,
/// and for `Recent` the sign-in at most ten minutes (either way) from the clock read after the
/// lock. `Any` ignores the age.
pub(super) async fn a_session_is_judged_under_the_lock(backend: Backend) {
    let (database, db, store, clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let session = session_of(&alice, T0);
    assert_eq!(session.account(), alice.id());
    for (now, recent) in [
        (T0, true),
        (T0 + 600, true),
        (T0 + 601, false),
        (T0 - 600, true),
        (T0 - 601, false),
    ] {
        clock.set(at(now));
        assert_eq!(
            in_session(&db, &store, &session, Recency::Recent)
                .await
                .is_some(),
            recent,
            "recent at {}",
            now - T0
        );
        assert!(
            in_session(&db, &store, &session, Recency::Any)
                .await
                .is_some(),
            "any at {}",
            now - T0
        );
    }
    clock.set(at(T0));

    let bob = create_with(
        &db,
        &store,
        "bobby",
        "bob@example.com",
        NewStanding::Assumed,
    )
    .await
    .account();
    let bobs = session_of(&bob, T0);
    execute(
        &db,
        &format!(
            "UPDATE {TABLE} SET status = 'disabled' WHERE id = {}",
            bob.id()
        ),
    )
    .await;
    assert_eq!(
        in_session(&db, &store, &bobs, Recency::Any).await,
        None,
        "disabled since the request read the account"
    );

    bump(&db, &store, alice.id()).await;
    for recency in [Recency::Any, Recency::Recent] {
        assert_eq!(
            in_session(&db, &store, &session, recency).await,
            None,
            "signed out everywhere"
        );
    }
    close(database, db).await;
}

/// Holds the row lock on account `id` on `holder`: `FOR UPDATE` in an open transaction.
#[cfg(feature = "database-container-tests")]
async fn hold_the_account(
    holder: &DatabaseConnection,
    id: AccountId,
) -> sea_orm::DatabaseTransaction {
    let txn = aster_forge_db::transaction::begin(holder)
        .await
        .expect("begin");
    txn.execute_sql(&format!(
        "SELECT id FROM {TABLE} WHERE id = {id} FOR UPDATE"
    ))
    .await
    .expect("lock the row");
    txn
}

/// `lock_session` judges recency on the clock read after the account lock. A session
/// that is recent (600 s) while another transaction holds the account and stale (601 s) once it
/// is released is `SignInAgain` when the lock had to wait. The clock tells the two sides of the
/// lock apart (`LockAwareClock`): a store that read it before the lock would read 600 s and hold
/// the account. `PostgreSQL` and `MySQL` only: on `SQLite` the writer lock is taken at `BEGIN
/// IMMEDIATE`, before any read, and no lock wait can be observed.
#[cfg(feature = "database-container-tests")]
pub(super) async fn recency_reads_the_clock_after_the_lock_wait(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let session = session_of(&alice, T0);
    let mut connections = independent_connections(&database, 2).await;
    let waiter = connections.pop().expect("waiter");
    let observed = Session::of(&waiter)
        .await
        .expect("session")
        .expect("not SQLite");
    let holder = connections.pop().expect("holder");
    let holding = hold_the_account(&holder, alice.id()).await;
    let clock = Arc::new(LockAwareClock::new(T0 + 600, T0 + 601));
    let waiting = ready_store(&db, clock.clone()).await;
    let mut judging = tokio::spawn({
        let waiter = waiter.clone();
        async move { in_session(&waiter, &waiting, &session, Recency::Recent).await }
    });
    wait_for_lock_waiter(&db, &[observed], &mut judging, "lock_session waits").await;
    clock.release();
    aster_forge_db::transaction::commit(holding)
        .await
        .expect("release the row");
    let held = judging.await.expect("task");
    assert_eq!(
        clock.reads_while_held(),
        0,
        "no read while the lock is held"
    );
    assert_eq!(held, None, "recency is judged after the wait");
    holder.close().await.expect("close");
    waiter.close().await.expect("close");
    close(database, db).await;
}

/// The lock is the first statement, and the decision is made on what it read. A sign-in waits
/// while an administrator's transaction disables the account; once that commits, the first factor
/// no longer counts, also on `MySQL`, where an earlier plain read would have fixed the snapshot.
/// The same for a session whose account signed out everywhere meanwhile.
#[cfg(feature = "database-container-tests")]
pub(super) async fn a_lock_decides_on_what_committed_while_it_waited(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let factor = FirstFactor::passkey(&alice, PasskeyVerification::UserVerified);
    let session = session_of(&alice, T0);
    for (change, judge_session) in [
        ("status = 'disabled'", false),
        ("session_version = session_version + 1", true),
    ] {
        let mut connections = independent_connections(&database, 2).await;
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
                "UPDATE {TABLE} SET {change} WHERE id = {}",
                alice.id()
            ))
            .await
            .expect("an uncommitted change");
        let mut deciding = tokio::spawn({
            let (store, waiter) = (store.clone(), waiter.clone());
            async move {
                if judge_session {
                    in_session(&waiter, &store, &session, Recency::Any).await
                } else {
                    signed_in(&waiter, &store, &factor).await
                }
            }
        });
        wait_for_lock_waiter(&db, &[observed], &mut deciding, "the lock waits").await;
        aster_forge_db::transaction::commit(holding)
            .await
            .expect("commit the change");
        assert_eq!(
            deciding.await.expect("task"),
            None,
            "{change}: decided on the committed row"
        );
        holder.close().await.expect("close");
        waiter.close().await.expect("close");
        execute(
            &db,
            &format!(
                "UPDATE {TABLE} SET status = 'active', session_version = 1 WHERE id = {}",
                alice.id()
            ),
        )
        .await;
    }
    close(database, db).await;
}

/// In a product without second factors ([`NoSecondFactors`]) a password or a passkey completes the
/// sign-in under the account's lock; a first factor recorded for a second-factor step does not,
/// and a product with Forge's second-factor tables can't make the step at all (the MFA tests).
pub(super) async fn without_second_factors_a_first_factor_signs_in(backend: Backend) {
    let (database, db, store, clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let no_second = NoSecondFactors::connect(&migrate(&db, clock).await.expect("migrate"))
        .expect("no second-factor tables");
    let complete = async |by: &FirstFactor| {
        with_transaction(&AuthConnection::new(&db), async |auth| {
            let SignInLock::Pending(pending) = store.lock_first_factor(auth, by).await? else {
                return Ok::<_, AccountStoreError>(None);
            };
            Ok(no_second
                .sign_in(pending.advance::<Mfa>())
                .map(|signed_in| signed_in.held().account().id()))
        })
        .await
        .expect("sign-in")
    };
    assert_eq!(
        complete(&FirstFactor::passkey(
            &alice,
            PasskeyVerification::PresenceOnly
        ))
        .await,
        Some(alice.id()),
        "one factor is enough without second factors"
    );
    assert_eq!(
        complete(&FirstFactor::from_mfa_flow(
            alice.id(),
            alice.session_version()
        ))
        .await,
        None,
        "a recorded first factor never signs in alone"
    );
    close(database, db).await;
}
