//! `reverify`: "confirm it's you" in a live session. The session counts as just signed in, on the
//! clock read under the lock, and nothing else about it changes. A product without second factors
//! completes it with `NoSecondFactors`; the MFA tests cover the second-factor step.

use aster_forge_auth::accounts::{NoSecondFactors, ReverifyInput, ReverifyLock, SessionProofError};

use super::*;

/// A passkey with user verification of `account`.
fn passkey_of(account: &Account) -> FirstFactor {
    FirstFactor::passkey(account, PasskeyVerification::UserVerified)
}

/// The product's session rows: the key is the token's `sid`.
const SESSIONS: &str = "product_sessions";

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
/// factor: what it confirmed, or `None`. Writes nothing of the product's.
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
            .sign_in(pending.advance::<Mfa>(), input)
            .map(|reverified| {
                let (_, session, signed_in_at) = reverified.into_parts();
                Confirmed {
                    session,
                    signed_in_at,
                }
            }))
    })
    .await
    .expect("reverify")
}

/// Why the product's confirmation did not commit.
#[derive(Debug)]
enum ConfirmError {
    Store(AccountStoreError),
    Database(aster_forge_db::DbError),
    /// The session row is gone or revoked: rolled back.
    NoSession,
}

impl From<AccountStoreError> for ConfirmError {
    fn from(error: AccountStoreError) -> Self {
        Self::Store(error)
    }
}

impl From<aster_forge_db::DbError> for ConfirmError {
    fn from(error: aster_forge_db::DbError) -> Self {
        Self::Database(error)
    }
}

impl std::fmt::Display for ConfirmError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Store(error) => write!(formatter, "store: {error}"),
            Self::Database(error) => write!(formatter, "database: {error}"),
            Self::NoSession => formatter.write_str("no live session row"),
        }
    }
}

/// The product's whole confirmation, as the docs describe it: reverify, the second-factor step,
/// and the update of exactly this one live session row, else a rollback.
async fn confirm(
    db: &DatabaseConnection,
    store: &AccountStore,
    steps: &NoSecondFactors,
    session: &SessionProof,
    by: &FirstFactor,
) -> Result<bool, ConfirmError> {
    with_transaction(&AuthConnection::new(db), async |auth| {
        let ReverifyLock::Pending(pending) = store.reverify(auth, session).await? else {
            return Ok(false);
        };
        let Some(reverified) =
            steps.sign_in(pending.advance::<Mfa>(), ReverifyInput::FirstFactor(by))
        else {
            return Ok(false);
        };
        let (held, session, signed_in_at) = reverified.into_parts();
        let updated = held
            .auth()
            .transaction()
            .execute_raw(Statement::from_string(
                db.get_database_backend(),
                format!(
                    "UPDATE {SESSIONS} SET signed_in_at = {} WHERE id = '{}' AND account_id = {} \
                     AND revoked = 0",
                    signed_in_at.timestamp(),
                    session.as_str(),
                    held.account().id()
                ),
            ))
            .await
            .map_err(aster_forge_db::DbError::from)?;
        if updated.rows_affected() != 1 {
            return Err(ConfirmError::NoSession);
        }
        Ok(true)
    })
    .await
}

/// The sign-in time of the product's session row `id`.
async fn session_signed_in_at(db: &DatabaseConnection, id: &str) -> Option<i64> {
    scalar(
        db,
        &format!("SELECT signed_in_at FROM {SESSIONS} WHERE id = '{id}'"),
    )
    .await
}

/// The proof of `account`'s session `id`, signed in at the time its row holds.
async fn proof_from_row(db: &DatabaseConnection, account: &Account, id: &str) -> SessionProof {
    let signed_in = session_signed_in_at(db, id).await.expect("row");
    SessionProof::new(
        &verified(
            &tokens_of(account, id, Restriction::None, T0).access_token,
            AuthTokenType::Access,
            T0,
        ),
        account,
        at(signed_in),
    )
    .expect("a session proof")
}

/// Of two sessions of one account, only the one confirmed in place moves its sign-in time and
/// becomes recent; a session revoked on its own confirms nothing and the transaction rolls back.
pub(super) async fn only_the_confirmed_session_moves(backend: Backend) {
    let (database, db, store, clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    execute(
        &db,
        &format!(
            "CREATE TABLE {SESSIONS} (id VARCHAR(64) PRIMARY KEY, account_id BIGINT NOT NULL, \
             signed_in_at BIGINT NOT NULL, revoked INTEGER NOT NULL)"
        ),
    )
    .await;
    for id in ["session-1", "session-2"] {
        execute(
            &db,
            &format!(
                "INSERT INTO {SESSIONS} (id, account_id, signed_in_at, revoked) \
                 VALUES ('{id}', {}, {T0}, 0)",
                alice.id()
            ),
        )
        .await;
    }
    let steps = no_second(&db).await;
    clock.set(at(T0 + 3600));
    let first = proof_from_row(&db, &alice, "session-1").await;
    let passkey = FirstFactor::passkey(&alice, PasskeyVerification::PresenceOnly);
    assert!(
        confirm(&db, &store, &steps, &first, &passkey)
            .await
            .expect("confirmed"),
        "session-1 confirmed"
    );
    assert_eq!(
        (
            session_signed_in_at(&db, "session-1").await,
            session_signed_in_at(&db, "session-2").await
        ),
        (Some(T0 + 3600), Some(T0)),
        "only the confirmed session row moved"
    );
    let second = proof_from_row(&db, &alice, "session-2").await;
    assert!(
        in_session(
            &db,
            &store,
            &proof_from_row(&db, &alice, "session-1").await,
            Recency::Recent
        )
        .await
        .is_some(),
        "the confirmed session is recent"
    );
    assert_eq!(
        in_session(&db, &store, &second, Recency::Recent).await,
        None,
        "the other one is not"
    );

    execute(
        &db,
        &format!("UPDATE {SESSIONS} SET revoked = 1 WHERE id = 'session-2'"),
    )
    .await;
    assert!(
        matches!(
            confirm(&db, &store, &steps, &second, &passkey).await,
            Err(ConfirmError::NoSession)
        ),
        "a revoked session row: rolled back"
    );
    assert_eq!(
        session_signed_in_at(&db, "session-2").await,
        Some(T0),
        "nothing moved"
    );
    close(database, db).await;
}

/// A session too old for [`Recency::Recent`] proves itself again: the new sign-in time is the
/// clock read under the lock, a session proof made with it is recent, the session version does not
/// move (the session, and every other one, stays live), and a stale session still needs it.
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

    let reverified = reverified(
        &db,
        &store,
        &stale,
        &FirstFactor::passkey(&alice, PasskeyVerification::PresenceOnly),
    )
    .await
    .expect("the same account, live, at its version");
    assert_eq!(
        reverified,
        Confirmed {
            session: SessionId::new("session-1").expect("id"),
            signed_in_at: at(T0 + 3600),
        },
        "the clock under the lock, for the proof's session"
    );
    let after = locked(&db, &store, alice.id()).await.expect("live");
    assert_eq!(
        after.session_version(),
        alice.session_version(),
        "no session ends"
    );
    let renewed = SessionProof::new(
        &verified(
            &tokens(&alice, Restriction::None, T0).access_token,
            AuthTokenType::Access,
            T0,
        ),
        &after,
        reverified.signed_in_at,
    )
    .expect("the same session");
    assert!(
        in_session(&db, &store, &renewed, Recency::Recent)
            .await
            .is_some(),
        "recent with its new sign-in time"
    );
    assert!(
        in_session(&db, &store, &stale, Recency::Any)
            .await
            .is_some(),
        "the session itself is still live"
    );
    close(database, db).await;
}

/// Refused, with nothing written, when the factor is another account's, the factor passed
/// before the account's sessions were ended, the session ended, or the account may no longer
/// sign in.
pub(super) async fn reverify_refuses_what_sign_in_would(backend: Backend) {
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
    let session = session_of(&db, &alice, T0).await;
    let before = alice.session_version();

    assert_eq!(
        SessionProof::new(
            &verified(
                &tokens(&alice, Restriction::MustChangePassword, T0).access_token,
                AuthTokenType::Access,
                T0,
            ),
            &alice,
            at(T0),
        ),
        Err(SessionProofError::Restricted),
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
