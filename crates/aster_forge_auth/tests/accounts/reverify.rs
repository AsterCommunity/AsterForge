//! `reverify`: "confirm it's you" in a live session. The session's own row counts as just signed
//! in, on the clock read under the lock, and nothing else about it changes. A product without
//! second factors completes it with `NoSecondFactors`; the MFA tests cover the second-factor step.
#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use aster_forge_auth::sessions::SessionProofError;
use aster_forge_auth::sign_in::ReverifyLock;
use aster_forge_auth::sign_in::{NoSecondFactors, ReverifyInput};

use super::*;

/// A passkey with user verification of `account`.
fn passkey_of(account: &Account) -> FirstFactor {
    FirstFactor::passkey(account, PasskeyVerification::UserVerified)
}

/// What a confirmation completed: the session it named and its new sign-in time.
#[derive(Debug, PartialEq, Eq)]
struct Confirmed {
    session: SessionId,
    signed_in_at: DateTime<Utc>,
}

/// The second-factor step of this product, which has none.
async fn no_second(db: &DatabaseConnection) -> NoSecondFactors {
    let ready = migrate(db, Arc::new(aster_forge_utils::time::SystemClock))
        .await
        .expect("migrate");
    NoSecondFactors::connect(&ready)
        .await
        .expect("no second-factor tables")
}

/// [`AccountStore::reverify`] and the second-factor step in one transaction, with a first
/// factor: what it confirmed, or `None`.
async fn reverified(
    db: &DatabaseConnection,
    store: &AccountStore,
    session: &SessionProof,
    by: &FirstFactor,
) -> Option<Confirmed> {
    reverified_with(db, store, session, ReverifyInput::FirstFactor(by)).await
}

/// [`reverified`] with any input.
async fn reverified_with(
    db: &DatabaseConnection,
    store: &AccountStore,
    session: &SessionProof,
    input: ReverifyInput<'_>,
) -> Option<Confirmed> {
    let steps = no_second(db).await;
    with_transaction(&AuthConnection::new(db), async |auth| {
        let ReverifyLock::Pending(pending) = store.reverify(auth, session).await? else {
            return Ok::<_, AccountStoreError>(None);
        };
        Ok(steps
            .sign_in(pending, input)
            .await?
            .map(|reverified| Confirmed {
                session: reverified.session().clone(),
                signed_in_at: reverified.signed_in_at(),
            }))
    })
    .await
    .expect("reverify")
}

/// The sign-in time the session row of `session` holds, if it is live.
async fn row_signed_in_at(
    db: &DatabaseConnection,
    account: AccountId,
    session: &SessionId,
) -> Option<DateTime<Utc>> {
    sessions_at(db, T0)
        .await
        .list_in(db, account)
        .await
        .expect("list")
        .into_iter()
        .find(|info| &info.session == session)
        .map(|info| info.signed_in_at)
}

/// A session too old for [`Recency::Recent`] proves itself again: its row's new sign-in time is
/// the clock read under the lock, the same proof is now recent, and the session version does not
/// move.
pub(super) async fn a_reverified_session_counts_as_just_signed_in(backend: Backend) {
    let (database, db, store, clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let stale = session_of(&db, &alice, T0).await;
    clock.set(at(T0 + 3600));
    assert_eq!(
        in_session(&db, &store, &stale, Recency::Recent).await,
        None,
        "an hour-old sign-in is not recent"
    );
    let reverified = reverified(&db, &store, &stale, &passkey_of(&alice))
        .await
        .expect("the same account, live, at its version");
    assert_eq!(
        reverified,
        Confirmed {
            session: stale.session().clone(),
            signed_in_at: at(T0 + 3600),
        },
        "the clock under the lock, for the proof's session"
    );
    assert_eq!(
        row_signed_in_at(&db, alice.id(), stale.session()).await,
        Some(at(T0 + 3600)),
        "written to the session's row"
    );
    assert!(
        in_session(&db, &store, &stale, Recency::Recent)
            .await
            .is_some(),
        "recent with its new sign-in time"
    );
    let after = locked(&db, &store, alice.id()).await.expect("live");
    assert_eq!(
        after.session_version(),
        alice.session_version(),
        "no session ends"
    );
    close(database, db).await;
}

/// Of two sessions of one account, only the one confirmed in place moves its sign-in time and
/// becomes recent; a session revoked on its own confirms nothing.
pub(super) async fn only_the_confirmed_session_moves(backend: Backend) {
    let (database, db, store, clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let first = session_of(&db, &alice, T0).await;
    let second = session_of(&db, &alice, T0).await;
    assert_ne!(first.session(), second.session(), "two sessions");
    clock.set(at(T0 + 3600));
    assert!(
        reverified(&db, &store, &first, &passkey_of(&alice))
            .await
            .is_some()
    );
    assert_eq!(
        (
            row_signed_in_at(&db, alice.id(), first.session()).await,
            row_signed_in_at(&db, alice.id(), second.session()).await
        ),
        (Some(at(T0 + 3600)), Some(at(T0))),
        "only the confirmed session's row moved"
    );
    assert!(
        in_session(&db, &store, &first, Recency::Recent)
            .await
            .is_some(),
        "the confirmed session is recent"
    );
    assert_eq!(
        in_session(&db, &store, &second, Recency::Recent).await,
        None,
        "the other one is not"
    );

    let sessions = sessions_at(&db, T0 + 3600).await;
    let revoked = with_transaction(&AuthConnection::new(&db), async |auth| {
        let AccountLock::Held(held) = store.lock(auth, alice.id()).await? else {
            panic!("live");
        };
        sessions.revoke_in(&held, second.session()).await
    })
    .await
    .expect("revoke");
    assert_eq!(revoked, Revocation::Revoked, "signed out one device");
    assert_eq!(
        reverified(&db, &store, &second, &passkey_of(&alice)).await,
        None,
        "a revoked session confirms nothing"
    );
    assert_eq!(
        in_session(&db, &store, &second, Recency::Any).await,
        None,
        "and acts for nothing"
    );
    close(database, db).await;
}

/// Refused, with nothing written, when the factor is another account's, the factor passed
/// before the account's sessions were ended, the session ended, or the account may no longer
/// sign in.
pub(super) async fn reverify_refuses_what_sign_in_would(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let bob = create_with(&db, &store, "bobby", "bob@example.com")
        .await
        .account();
    let session = session_of(&db, &alice, T0).await;
    let before = alice.session_version();

    let (restricted, _) = live_session(&db, &alice, T0).await;
    execute(
        &db,
        &format!(
            "UPDATE {} SET restriction = 'must_change_password' WHERE account_id = {} \
             AND restriction = 'none' AND id <> '{}'",
            aster_forge_auth::SESSIONS_TABLE,
            alice.id(),
            session.session().as_str()
        ),
    )
    .await;
    let restricted = sessions_at(&db, T0)
        .await
        .live(&restricted.access_token)
        .await
        .expect("read")
        .expect("live");
    assert_eq!(
        SessionProof::new(&restricted),
        Err(SessionProofError::Restricted(
            Restriction::MustChangePassword
        )),
        "a session that must change its password can't ask"
    );
    assert_eq!(
        reverified_with(&db, &store, &session, ReverifyInput::Totp("123456")).await,
        None,
        "a code, without second factors"
    );
    assert_eq!(
        reverified(&db, &store, &session, &passkey_of(&bob)).await,
        None,
        "another account's factor"
    );

    // The factor passed, then the account's sessions were ended.
    let old_factor = passkey_of(&alice);
    bump(&db, &store, alice.id()).await;
    let moved = locked(&db, &store, alice.id()).await.expect("live");
    let new_session = session_of(&db, &moved, T0).await;
    assert_eq!(
        reverified(&db, &store, &new_session, &old_factor).await,
        None,
        "a factor from before the sessions ended"
    );
    assert_eq!(
        reverified(&db, &store, &session, &old_factor).await,
        None,
        "a session that ended, with a factor from its own version"
    );
    assert_eq!(
        reverified(&db, &store, &session, &passkey_of(&moved)).await,
        None,
        "a session that ended, with a current factor: only the lock sees it"
    );

    execute(
        &db,
        &format!(
            "UPDATE {TABLE} SET status = 'disabled' WHERE id = {}",
            alice.id()
        ),
    )
    .await;
    assert_eq!(
        reverified(&db, &store, &new_session, &passkey_of(&moved)).await,
        None,
        "a disabled account"
    );
    assert_eq!(
        scalar::<i64>(
            &db,
            &format!(
                "SELECT session_version FROM {TABLE} WHERE id = {}",
                alice.id()
            )
        )
        .await,
        Some(<i64 as TryFrom<u64>>::try_from(before.value()).expect("version") + 1),
        "only the explicit bump moved the version"
    );
    close(database, db).await;
}

/// The new sign-in time is read after the account lock: a reverify that waits for another
/// transaction holding the account gets the time after the wait. `PostgreSQL` and `MySQL` only, as
/// for `recency_reads_the_clock_after_the_lock_wait`.
#[cfg(feature = "database-container-tests")]
pub(super) async fn reverify_reads_the_clock_after_the_lock_wait(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let session = session_of(&db, &alice, T0).await;
    let factor = passkey_of(&alice);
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
    let mut proving = tokio::spawn({
        let waiter = waiter.clone();
        async move { reverified(&waiter, &waiting, &session, &factor).await }
    });
    wait_for_lock_waiter(&db, &[observed], &mut proving, "reverify waits").await;
    clock.release();
    aster_forge_db::transaction::commit(holding)
        .await
        .expect("release the row");
    let reverified = proving.await.expect("task").expect("live");
    assert_eq!(
        clock.reads_while_held(),
        0,
        "no read while the lock is held"
    );
    assert_eq!(
        reverified.signed_in_at,
        at(T0 + 601),
        "the time after the wait"
    );
    holder.close().await.expect("close");
    waiter.close().await.expect("close");
    close(database, db).await;
}
