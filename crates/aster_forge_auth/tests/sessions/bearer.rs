//! Bearer sessions (a launcher's): live until they end like a browser session, rotated in place
//! with a fence, capped per account, revoked apart from browser sessions, and never acting as a
//! signed-in user.
#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use aster_forge_auth::sessions::BearerSessions;
use aster_forge_auth::sessions::{Actor, AdminLock};
use aster_forge_auth::sessions::{BearerIssue, IssuedBearer, SessionCredential};

use super::*;

/// A launcher token lives a day.
pub(super) const BEARER_LIFETIME: TokenLifetime = TokenLifetime::secs::<86_400>();

/// Why a launcher's sign-in got no bearer session.
#[derive(Debug, PartialEq, Eq)]
enum NoBearer {
    /// The sign-in waits for the access review a password reset made due (only the reset's
    /// sign-in opens a session meanwhile).
    AccessReviewInProgress,
    /// Its sessions would be restricted, which a launcher can't act on.
    Restricted(Restriction),
}

/// What issuing a bearer session of `account` the real way at `signed_in` gives, keeping at most
/// `keep` per account.
async fn issue_bearer(
    db: &DatabaseConnection,
    account: &Account,
    signed_in: i64,
    keep: BearerSessions,
) -> Result<IssuedBearer, NoBearer> {
    let ready = migrate(db, Arc::new(ManualClock::new(at(signed_in))))
        .await
        .expect("migrate");
    let accounts = AccountStore::connect(&ready, ()).expect("store");
    let sessions = sessions_at(db, signed_in).await;
    let no_second = NoSecondFactors::connect(&ready)
        .await
        .expect("no second factors");
    let factor = FirstFactor::passkey(account, PasskeyVerification::UserVerified);
    with_transaction(&AuthConnection::new(db), async |auth| {
        let pending = match accounts.lock_first_factor(auth, &factor).await? {
            SignInLock::Pending(pending) => pending,
            SignInLock::AccessReviewInProgress => {
                return Ok::<_, AccountStoreError>(Err(NoBearer::AccessReviewInProgress));
            }
            SignInLock::Refused => panic!("the account may sign in"),
        };
        let signed_in = no_second
            .sign_in(pending, SecondFactorInput::None)
            .await?
            .expect("signed in");
        Ok(
            match sessions
                .issue_bearer_in(signed_in, BEARER_LIFETIME, keep)
                .await?
            {
                BearerIssue::Issued(_, issued) => Ok(issued),
                BearerIssue::Restricted(_, restriction) => Err(NoBearer::Restricted(restriction)),
            },
        )
    })
    .await
    .expect("issue")
}

/// A bearer session of `account` issued the real way at `signed_in`, keeping at most `keep` per
/// account: its `sid` and token.
pub(super) async fn bearer_session(
    db: &DatabaseConnection,
    account: &Account,
    signed_in: i64,
    keep: BearerSessions,
) -> (SessionId, String) {
    let issued = issue_bearer(db, account, signed_in, keep)
        .await
        .expect("an unrestricted account");
    let session = issued.session().clone();
    (session, issued.into_token().into_string())
}

/// The launcher's invalidate of `token` under `account`'s lock at `now`.
async fn invalidated(
    db: &DatabaseConnection,
    account: AccountId,
    token: &str,
    now: i64,
) -> Revocation {
    let sessions = sessions_at(db, now).await;
    let store = ready_store(db, Arc::new(ManualClock::new(at(now)))).await;
    with_transaction(&AuthConnection::new(db), async |auth| {
        let AccountLock::Held(held) = store.lock(auth, account).await? else {
            panic!("live");
        };
        sessions.revoke_bearer_in(&held, token).await
    })
    .await
    .expect("invalidate")
}

/// Whether `token` has a live bearer session at `now`.
async fn bearer_live(db: &DatabaseConnection, token: &str, now: i64) -> bool {
    sessions_at(db, now)
        .await
        .bearer(token)
        .await
        .expect("read")
        .is_some()
}

/// The rotation of `token` under `account`'s lock, the store's clock at `now`.
async fn rotated(
    db: &DatabaseConnection,
    account: AccountId,
    token: &str,
    now: i64,
) -> Option<IssuedBearer> {
    let sessions = sessions_at(db, now).await;
    let store = ready_store(db, Arc::new(ManualClock::new(at(now)))).await;
    with_transaction(&AuthConnection::new(db), async |auth| {
        let AccountLock::Held(held) = store.lock(auth, account).await? else {
            panic!("live");
        };
        sessions
            .rotate_bearer_in(&held, token, BEARER_LIFETIME)
            .await
    })
    .await
    .expect("rotate")
}

pub(super) const KEEP: BearerSessions = BearerSessions::new::<10>();

/// What [`Sessions::bearer_by_id`] answers for `sid` at `now`: `Some` with the session's account,
/// `None`, or the error.
async fn by_id(
    db: &DatabaseConnection,
    sid: &SessionId,
    now: i64,
) -> Result<Option<(AccountId, SessionId)>, AccountStoreError> {
    sessions_at(db, now)
        .await
        .bearer_by_id(sid)
        .await
        .map(|request| request.map(|request| (request.account().id(), request.session().clone())))
}

/// `bearer_by_id` reads a bearer session by its id with the rule `bearer` applies: `Some` for a
/// live bearer session, also after a rotation; `None` for an unknown id, a browser session's id,
/// and once the session is revoked or expired, its version moved, or its account was disabled or
/// deleted.
pub(super) async fn a_bearer_session_is_read_by_its_id(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let (session, token) = bearer_session(&db, &alice, T0, KEEP).await;
    assert_eq!(
        by_id(&db, &session, T0).await.expect("read"),
        Some((alice.id(), session.clone())),
        "a live bearer session"
    );

    let rotated_at = T0 + 60;
    let issued = rotated(&db, alice.id(), &token, rotated_at)
        .await
        .expect("rotated");
    assert_eq!(issued.session(), &session, "a rotation keeps the id");
    assert_eq!(
        by_id(&db, &session, rotated_at).await.expect("read"),
        Some((alice.id(), session.clone())),
        "live after a rotation"
    );

    let unknown = SessionId::new("0123456789abcdef0123456789abcdef").expect("an id");
    assert_eq!(
        by_id(&db, &unknown, rotated_at).await.expect("read"),
        None,
        "an unknown id"
    );
    let (_, browser) = live_session(&db, &alice, rotated_at).await;
    let read = by_id(&db, browser.session(), rotated_at).await;
    assert!(
        matches!(read, Ok(None)),
        "a browser session's id is no bearer session: {read:?}"
    );

    assert_eq!(
        by_id(&db, &session, rotated_at + BEARER_LIFETIME.get::<i64>())
            .await
            .expect("read"),
        None,
        "expired"
    );

    let (other, other_token) = bearer_session(&db, &alice, rotated_at, KEEP).await;
    assert_eq!(
        invalidated(&db, alice.id(), &other_token, rotated_at).await,
        Revocation::Revoked
    );
    assert_eq!(
        by_id(&db, &other, rotated_at).await.expect("read"),
        None,
        "revoked"
    );
    assert!(
        by_id(&db, &session, rotated_at)
            .await
            .expect("read")
            .is_some(),
        "the other bearer session stays live"
    );

    // A password change bumps the version and revokes the rows in one transaction, so the row
    // check alone would end the session; moving only the version shows the version check holds.
    execute(
        &db,
        &format!(
            "UPDATE {TABLE} SET session_version = session_version + 1 WHERE id = {}",
            alice.id()
        ),
    )
    .await;
    assert_eq!(
        by_id(&db, &session, rotated_at).await.expect("read"),
        None,
        "the version moved"
    );

    let moved = locked(&db, &store, alice.id()).await.expect("live");
    let (again, _) = bearer_session(&db, &moved, rotated_at, KEEP).await;
    execute(
        &db,
        &format!(
            "UPDATE {TABLE} SET status = 'disabled' WHERE id = {}",
            alice.id()
        ),
    )
    .await;
    assert_eq!(
        by_id(&db, &again, rotated_at).await.expect("read"),
        None,
        "a disabled account"
    );

    let bob = create_with(&db, &store, "bobby", "bobby@example.com")
        .await
        .account();
    let (bobs, _) = bearer_session(&db, &bob, rotated_at, KEEP).await;
    mark_deleted(&db, bob.id()).await;
    assert_eq!(
        by_id(&db, &bobs, rotated_at).await.expect("read"),
        None,
        "a deleted account"
    );
    close(database, db).await;
}

/// A bearer session is live until its expiry, a version bump or the account's disabling ends it;
/// it is listed as a bearer session; its token is no access token.
pub(super) async fn a_bearer_session_is_live_until_it_ends(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let (session, token) = bearer_session(&db, &alice, T0, KEEP).await;
    assert_eq!(token.len(), 32, "32 hex characters, as launchers know them");
    let request = sessions_at(&db, T0)
        .await
        .bearer(&token)
        .await
        .expect("read")
        .expect("issued");
    assert_eq!(
        (request.account().id(), request.session()),
        (alice.id(), &session)
    );
    assert!(
        !bearer_live(&db, "0123456789abcdef0123456789abcdef", T0).await,
        "unknown"
    );
    assert_eq!(
        sessions_at(&db, T0)
            .await
            .list_in(&db, alice.id())
            .await
            .expect("list")
            .iter()
            .map(|info| (info.session.clone(), info.credential))
            .collect::<Vec<_>>(),
        vec![(session, SessionCredential::Bearer)],
        "listed as a bearer session"
    );
    assert!(
        sessions_at(&db, T0)
            .await
            .live(&token)
            .await
            .expect("read")
            .is_none(),
        "a bearer token makes no session proof"
    );
    assert!(
        !bearer_live(&db, &token, T0 + BEARER_LIFETIME.get::<i64>()).await,
        "expired"
    );

    bump(&db, &store, alice.id()).await;
    assert!(!bearer_live(&db, &token, T0).await, "the bump ended it");
    let moved = locked(&db, &store, alice.id()).await.expect("live");
    let (_, again) = bearer_session(&db, &moved, T0, KEEP).await;
    execute(
        &db,
        &format!(
            "UPDATE {TABLE} SET status = 'disabled' WHERE id = {}",
            alice.id()
        ),
    )
    .await;
    assert!(!bearer_live(&db, &again, T0).await, "a disabled account");
    close(database, db).await;
}

/// The rotation gives a new token on the same `sid` and stops the old one; a second rotation of
/// the old token (a concurrent refresh, a replay) gets nothing, as does another account's lock.
pub(super) async fn a_rotation_replaces_the_token_once(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let bob = create_with(&db, &store, "bobby", "bob@example.com")
        .await
        .account();
    let (session, first) = bearer_session(&db, &alice, T0, KEEP).await;
    assert!(
        rotated(&db, bob.id(), &first, T0 + 10).await.is_none(),
        "another account's lock rotates nothing"
    );
    let second = rotated(&db, alice.id(), &first, T0 + 10)
        .await
        .expect("the current token rotates");
    assert_eq!(second.session(), &session, "the same sid");
    let second = second.into_token().into_string();
    assert_ne!(second, first, "a new token");
    assert!(
        !bearer_live(&db, &first, T0 + 10).await,
        "the old token stops"
    );
    assert!(
        bearer_live(&db, &second, T0 + 10).await,
        "the new one is live"
    );
    assert!(
        rotated(&db, alice.id(), &first, T0 + 11).await.is_none(),
        "the old token rotates nothing a second time"
    );
    assert!(
        bearer_live(&db, &second, T0 + BEARER_LIFETIME.get::<i64>()).await,
        "the rotation renewed the expiry"
    );
    assert_eq!(
        invalidated(&db, alice.id(), &first, T0 + 12).await,
        Revocation::NotLive,
        "the replaced token invalidates nothing"
    );
    assert!(
        bearer_live(&db, &second, T0 + 12).await,
        "the rotated session stays"
    );
    assert_eq!(
        invalidated(&db, bob.id(), &second, T0 + 12).await,
        Revocation::NotLive,
        "nor does another account's lock"
    );
    assert_eq!(
        invalidated(&db, alice.id(), &second, T0 + 12).await,
        Revocation::Revoked,
        "the current token invalidates"
    );
    assert!(!bearer_live(&db, &second, T0 + 12).await, "invalidated");
    close(database, db).await;
}

/// Issuing beyond the cap revokes the oldest live bearer sessions, by their latest rotation or
/// issue; browser sessions don't count.
pub(super) async fn the_cap_revokes_the_oldest_bearer_sessions(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let keep = BearerSessions::new::<2>();
    let (browser, _) = live_session(&db, &alice, T0).await;
    let (_, oldest) = bearer_session(&db, &alice, T0, keep).await;
    let (_, middle) = bearer_session(&db, &alice, T0 + 10, keep).await;
    let oldest = rotated(&db, alice.id(), &oldest, T0 + 20)
        .await
        .expect("rotates")
        .into_token()
        .into_string();
    let (_, newest) = bearer_session(&db, &alice, T0 + 30, keep).await;
    assert_eq!(
        (
            bearer_live(&db, &oldest, T0 + 30).await,
            bearer_live(&db, &middle, T0 + 30).await,
            bearer_live(&db, &newest, T0 + 30).await,
        ),
        (true, false, true),
        "the least recently rotated or issued one went"
    );
    assert!(
        is_live_request(&db, &browser.access_token, T0 + 30).await,
        "the browser session doesn't count"
    );
    close(database, db).await;
}

/// A rotation stamped by an instance whose clock runs behind the issuing instance does not sort
/// that session older than its issue: the cap keeps the rotated session and revokes the genuinely
/// older one.
pub(super) async fn the_cap_does_not_age_a_session_rotated_by_a_slow_clock(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let keep = BearerSessions::new::<2>();
    let (_, early) = bearer_session(&db, &alice, T0 + 20, keep).await;
    let (_, late) = bearer_session(&db, &alice, T0 + 30, keep).await;
    let late = rotated(&db, alice.id(), &late, T0 + 10)
        .await
        .expect("rotates")
        .into_token()
        .into_string();
    let (_, newest) = bearer_session(&db, &alice, T0 + 40, keep).await;
    assert_eq!(
        (
            bearer_live(&db, &early, T0 + 40).await,
            bearer_live(&db, &late, T0 + 40).await,
            bearer_live(&db, &newest, T0 + 40).await,
        ),
        (false, true, true),
        "the earlier issue went; the rotated session keeps its issue time"
    );
    close(database, db).await;
}

/// A launcher's sign out ends the account's bearer sessions only; a browser's "sign out other
/// devices" ends browser sessions only; and a bearer row never acts for a session proof.
pub(super) async fn bearer_and_browser_sessions_end_apart(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let (this, this_live) = live_session(&db, &alice, T0).await;
    let (other, _) = live_session(&db, &alice, T0).await;
    let (_, launcher) = bearer_session(&db, &alice, T0, KEEP).await;
    let proof = SessionProof::new(&this_live).expect("a proof");
    let sessions = sessions_at(&db, T0).await;

    let others = with_transaction(&AuthConnection::new(&db), async |auth| {
        let SessionLock::Held(held) = store.lock_session(auth, &proof, Recency::Any).await? else {
            panic!("live");
        };
        sessions.revoke_others_in(&held).await
    })
    .await
    .expect("revoke others");
    assert!(
        bearer_live(&db, &launcher, T0).await,
        "the launcher stays signed in"
    );
    assert_eq!(others, 1, "the other browser session only");
    assert!(!is_live_request(&db, &other.access_token, T0).await);

    let revoked = with_transaction(&AuthConnection::new(&db), async |auth| {
        let AccountLock::Held(held) = store.lock(auth, alice.id()).await? else {
            panic!("live");
        };
        sessions.revoke_bearers_in(&held).await
    })
    .await
    .expect("sign out the launchers");
    assert!(
        is_live_request(&db, &this.access_token, T0).await,
        "the browser stays signed in"
    );
    assert_eq!(revoked, 1, "the launcher session only");
    assert!(
        !bearer_live(&db, &launcher, T0).await,
        "the launcher signed out"
    );
    assert_eq!(
        locked(&db, &store, alice.id())
            .await
            .expect("live")
            .session_version(),
        alice.session_version(),
        "no version bump"
    );

    let (_, again) = bearer_session(&db, &alice, T0, KEEP).await;
    let by_admin = with_transaction(&AuthConnection::new(&db), async |auth| {
        let AdminLock::Held(held) = store
            .lock_for_admin(auth, &Actor::Offline, alice.id(), Recency::Any)
            .await?
        else {
            panic!("administered");
        };
        sessions.revoke_bearers_in(&held).await
    })
    .await
    .expect("an administrator signs the launchers out");
    assert_eq!(by_admin, 1);
    assert!(
        !bearer_live(&db, &again, T0).await,
        "an administrator ends the launchers"
    );
    assert!(
        is_live_request(&db, &this.access_token, T0).await,
        "and leaves the browser"
    );
    close(database, db).await;
}

/// An account that must change its password gets no bearer session: a launcher can't act on the
/// restriction. One whose access review is due (after a password reset) gets none either, and
/// earlier: no sign-in but the reset's goes on during the review, even with a password change
/// due too. Nothing is written. With the stored flags cleared (set directly: this store test has
/// no flows) the launcher gets its session: the refusal reads the account, not something kept
/// elsewhere. The review's own session, its proof and the finish are
/// `tests/flows/access_review.rs` (`a_finished_review_goes_on_unrestricted`).
pub(super) async fn a_restricted_account_gets_no_bearer_session(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let set = async |db: &DatabaseConnection, columns: &str| {
        execute(
            db,
            &format!("UPDATE {TABLE} SET {columns} WHERE id = {}", alice.id()),
        )
        .await;
    };
    let refused = async |db: &DatabaseConnection, why: NoBearer| {
        let restricted = locked(db, &store, alice.id()).await.expect("live");
        assert_eq!(
            issue_bearer(db, &restricted, T0, KEEP).await.err(),
            Some(why),
            "refused"
        );
        assert!(
            sessions_at(db, T0)
                .await
                .list_in(db, alice.id())
                .await
                .expect("list")
                .is_empty(),
            "nothing written"
        );
    };
    set(&db, "must_change_password = TRUE").await;
    refused(&db, NoBearer::Restricted(Restriction::MustChangePassword)).await;
    set(&db, "access_review_due = TRUE").await;
    refused(&db, NoBearer::AccessReviewInProgress).await;
    set(&db, "must_change_password = FALSE").await;
    refused(&db, NoBearer::AccessReviewInProgress).await;
    set(&db, "access_review_due = FALSE").await;
    let reviewed = locked(&db, &store, alice.id()).await.expect("live");
    assert!(
        issue_bearer(&db, &reviewed, T0, KEEP).await.is_ok(),
        "the launcher signs in after the review"
    );
    close(database, db).await;
}

/// What one `sessions::test_support::issue_bearer` call answered, owned so it outlives the
/// transaction.
#[cfg(feature = "test-support")]
enum Minted {
    Issued(IssuedBearer),
    Restricted(Restriction),
    Missing,
}

/// One mint of a bearer session for `account` through the test-support helper.
#[cfg(feature = "test-support")]
async fn minted(
    db: &DatabaseConnection,
    store: &AccountStore,
    sessions: &Sessions,
    account: AccountId,
    keep: BearerSessions,
) -> Minted {
    with_transaction(&AuthConnection::new(db), async |auth| {
        Ok::<_, AccountStoreError>(
            match aster_forge_auth::sessions::test_support::issue_bearer(
                store,
                sessions,
                auth,
                account,
                BEARER_LIFETIME,
                keep,
            )
            .await
            .expect("issued")
            {
                Some(BearerIssue::Issued(_, issued)) => Minted::Issued(issued),
                Some(BearerIssue::Restricted(_, restriction)) => Minted::Restricted(restriction),
                None => Minted::Missing,
            },
        )
    })
    .await
    .expect("transaction")
}

/// The issued session of a mint that must have succeeded.
#[cfg(feature = "test-support")]
fn issued(minted: Minted) -> IssuedBearer {
    match minted {
        Minted::Issued(issued) => issued,
        Minted::Restricted(_) | Minted::Missing => {
            panic!("a live unrestricted account is issued a bearer session")
        }
    }
}

/// The test-support helper mints a live bearer session for an existing account in the caller's
/// transaction: the store's own `bearer` and `bearer_by_id` find it, a restricted account gets
/// `Restricted` with nothing written, and an id with no live account answers `None`.
#[cfg(feature = "test-support")]
pub(super) async fn a_test_support_bearer_session_is_live(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let sessions = sessions_at(&db, T0).await;
    let set = async |columns: &str| {
        execute(
            &db,
            &format!("UPDATE {TABLE} SET {columns} WHERE id = {}", alice.id()),
        )
        .await;
    };
    assert!(
        matches!(
            minted(&db, &store, &sessions, AccountId::new(9_999), KEEP).await,
            Minted::Missing
        ),
        "an id with no live account answers None"
    );
    set("must_change_password = TRUE").await;
    assert!(
        matches!(
            minted(&db, &store, &sessions, alice.id(), KEEP).await,
            Minted::Restricted(Restriction::MustChangePassword)
        ),
        "a restricted account gets Restricted"
    );
    assert!(
        sessions
            .list_in(&db, alice.id())
            .await
            .expect("list")
            .is_empty(),
        "a restricted account gets no row"
    );
    set("must_change_password = FALSE").await;
    let issued = issued(minted(&db, &store, &sessions, alice.id(), KEEP).await);
    let sid = issued.session().clone();
    let token = issued.into_token().into_string();
    assert_eq!(
        sessions_at(&db, T0)
            .await
            .bearer(&token)
            .await
            .expect("read")
            .map(|request| (request.account().id(), request.session().clone())),
        Some((alice.id(), sid.clone())),
        "the minted token is live for its account and session"
    );
    assert_eq!(
        by_id(&db, &sid, T0).await.expect("read"),
        Some((alice.id(), sid)),
        "the minted session reads by its id"
    );
    close(database, db).await;
}

/// The test-support helper relays the caller's `keep` to `issue_bearer_in`: with `keep = 1` each
/// new bearer session revokes the oldest one.
#[cfg(feature = "test-support")]
pub(super) async fn a_test_support_bearer_session_honours_keep(backend: Backend) {
    let (database, db, store, clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let sessions = sessions_at(&db, T0).await;
    let one = BearerSessions::new::<1>();
    let first = issued(minted(&db, &store, &sessions, alice.id(), KEEP).await)
        .into_token()
        .into_string();
    clock.set(at(T0 + 10));
    let second = issued(minted(&db, &store, &sessions, alice.id(), one).await)
        .into_token()
        .into_string();
    assert!(
        !bearer_live(&db, &first, T0 + 10).await,
        "keep = 1 revokes the oldest bearer session, as issue_bearer_in does"
    );
    clock.set(at(T0 + 20));
    let third = issued(minted(&db, &store, &sessions, alice.id(), one).await);
    let third_sid = third.session().clone();
    let third = third.into_token().into_string();
    assert!(!bearer_live(&db, &second, T0 + 20).await);
    assert!(bearer_live(&db, &third, T0 + 20).await);
    let live = sessions_at(&db, T0 + 20)
        .await
        .list_in(&db, alice.id())
        .await
        .expect("list");
    assert_eq!(live.len(), 1, "one bearer session kept");
    assert_eq!(
        live.first().expect("one kept session").session,
        third_sid,
        "the kept session is the newest"
    );
    close(database, db).await;
}

/// Whether `access_token` has a live browser session at `now`.
async fn is_live_request(db: &DatabaseConnection, access_token: &str, now: i64) -> bool {
    sessions_at(db, now)
        .await
        .live(access_token)
        .await
        .expect("read")
        .is_some()
}

/// Two rotations of one token at once on `PostgreSQL` and `MySQL` (a launcher retrying its
/// refresh): exactly one gets a new token.
#[cfg(feature = "database-container-tests")]
pub(super) async fn concurrent_rotations_get_one_token(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let (_, token) = bearer_session(&db, &alice, T0, KEEP).await;
    let connections = independent_connections(&database, 2).await;
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let tasks: Vec<_> = connections
        .into_iter()
        .map(|connection| {
            let (barrier, token, store) = (barrier.clone(), token.clone(), store.clone());
            let account = alice.id();
            tokio::spawn(async move {
                let sessions = sessions_at(&connection, T0 + 5).await;
                barrier.wait().await;
                let rotated = with_transaction(&AuthConnection::new(&connection), async |auth| {
                    let AccountLock::Held(held) = store.lock(auth, account).await? else {
                        panic!("live");
                    };
                    sessions
                        .rotate_bearer_in(&held, &token, BEARER_LIFETIME)
                        .await
                })
                .await
                .expect("rotate");
                connection.close().await.expect("close");
                rotated.is_some()
            })
        })
        .collect();
    let mut winners = 0;
    for task in tasks {
        winners += usize::from(task.await.expect("task"));
    }
    assert_eq!(winners, 1, "one rotation wins");
    close(database, db).await;
}

/// Rotating or invalidating another account's token, on `PostgreSQL` and `MySQL`, neither locks
/// nor changes that account's row: another transaction can still lock it at once.
#[cfg(feature = "database-container-tests")]
pub(super) async fn another_accounts_token_is_never_locked(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let bob = create_with(&db, &store, "bobby", "bob@example.com")
        .await
        .account();
    let (session, token) = bearer_session(&db, &alice, T0, KEEP).await;
    let mut connections = independent_connections(&database, 1).await;
    let probe = connections.pop().expect("probe");
    let sessions = sessions_at(&db, T0).await;
    let lock_now = format!(
        "SELECT id FROM {} WHERE id = '{}' FOR UPDATE NOWAIT",
        aster_forge_auth::SESSIONS_TABLE,
        session.as_str()
    );
    // Decide inside bob's transaction, assert after it ended: a panic with the transaction open
    // would leave its locks to the test database's teardown.
    let (rotated, invalidated, probed) =
        with_transaction(&AuthConnection::new(&db), async |auth| {
            let AccountLock::Held(held) = store.lock(auth, bob.id()).await? else {
                panic!("live");
            };
            let rotated = sessions
                .rotate_bearer_in(&held, &token, BEARER_LIFETIME)
                .await?
                .is_some();
            let invalidated = sessions.revoke_bearer_in(&held, &token).await?;
            // One statement on its own connection, outside any transaction: it locks or fails
            // at once.
            let probed = probe.execute_sql(&lock_now).await.map(|_| ());
            Ok::<_, AccountStoreError>((rotated, invalidated, probed))
        })
        .await
        .expect("bob's transaction");
    assert!(
        probed.is_ok(),
        "alice's row is not locked by bob's transaction: {probed:?}"
    );
    assert!(!rotated, "bob's lock rotates nothing of alice's");
    assert_eq!(
        invalidated,
        Revocation::NotLive,
        "bob's lock invalidates nothing of alice's"
    );
    assert!(
        bearer_live(&db, &token, T0).await,
        "alice's token untouched"
    );
    probe.close().await.expect("close");
    close(database, db).await;
}
