//! Counting live sessions per kind: each session `live` or `bearer` accepts is counted once, of
//! its own kind, and every other one not at all.

use aster_forge_auth::sessions::SessionCredential;

use super::bearer::{BEARER_LIFETIME, KEEP, bearer_session};
use super::*;

/// Signs out `session` of `account`, committed.
async fn revoke(
    db: &DatabaseConnection,
    store: &AccountStore,
    account: AccountId,
    session: &SessionId,
) {
    let sessions = sessions_at(db, T0).await;
    let revoked = with_transaction(&AuthConnection::new(db), async |auth| {
        let AccountLock::Held(held) = store.lock(auth, account).await? else {
            panic!("live");
        };
        sessions.revoke_in(&held, session).await
    })
    .await
    .expect("revoke");
    assert_eq!(revoked, Revocation::Revoked, "a live session");
}

/// How many of `browsers` (access tokens) and `bearers` (launcher tokens) `sessions` accepts.
async fn accepted(sessions: &Sessions, browsers: &[String], bearers: &[String]) -> (u64, u64) {
    let mut live = Vec::new();
    for token in browsers {
        live.push(sessions.live(token).await.expect("live").is_some());
    }
    let mut bearer = Vec::new();
    for token in bearers {
        bearer.push(sessions.bearer(token).await.expect("bearer").is_some());
    }
    let count = |accepted: Vec<bool>| {
        <u64 as TryFrom<usize>>::try_from(accepted.into_iter().filter(|accepted| *accepted).count())
            .expect("count")
    };
    (count(live), count(bearer))
}

/// The access token of a session of a new account `username` whose `flag` column is set, which
/// `live` accepts with `restriction`.
///
/// While an access review is due only the password reset's first factor signs in (#689), and
/// these tests have no reset: that session is made in place, a session signed in before the flag
/// and given the reset's restriction and origin, the session version unchanged.
async fn restricted_session(
    db: &DatabaseConnection,
    store: &AccountStore,
    username: &str,
    flag: &str,
    restriction: Restriction,
) -> String {
    let account = create_with(db, store, username, &format!("{username}@example.com"))
        .await
        .account();
    let set_flag = format!(
        "UPDATE {TABLE} SET {flag} = TRUE WHERE id = {}",
        account.id()
    );
    let review = restriction == Restriction::ReviewAccess;
    if !review {
        execute(db, &set_flag).await;
    }
    let (tokens, request) = live_session(db, &account, T0).await;
    if review {
        execute(db, &set_flag).await;
        execute(
            db,
            &format!(
                "UPDATE aster_forge_auth_sessions SET restriction = 'review_access', \
                 opened_by_reset = TRUE WHERE id = '{}'",
                request.session().as_str()
            ),
        )
        .await;
    }
    let request = sessions_at(db, T0)
        .await
        .live(&tokens.access_token)
        .await
        .expect("live")
        .expect("a live session");
    assert_eq!(request.restriction(), restriction, "{username}");
    tokens.access_token
}

/// `lifetime` before [`T0`]: a session issued then ends at `T0`.
fn before_t0(lifetime: TokenLifetime) -> i64 {
    T0.checked_sub(lifetime.get::<i64>()).expect("in range")
}

/// Both counts at `now`, on `db`: browser, bearer.
async fn counted(db: &DatabaseConnection, now: i64) -> (u64, u64) {
    let sessions = sessions_at(db, now).await;
    (
        sessions
            .count_live_in(db, SessionCredential::Browser)
            .await
            .expect("count"),
        sessions
            .count_live_in(db, SessionCredential::Bearer)
            .await
            .expect("count"),
    )
}

/// One live session of each kind is counted, under its own kind, and so are the two restricted
/// browser sessions (an account that must change its password, one whose access review is due;
/// neither gets a bearer session): `live` accepts them. Besides them there is one of each kind that
/// ended exactly at the count (and is counted a second before, when `bearer` accepts it too), one
/// revoked, and one of each account that changed one thing: its version moved (without its rows
/// revoked, which only raw SQL does, so the version alone decides), it was deleted, disabled, or is
/// awaiting activation. Each case differs from a live session in one clause, so each clause alone
/// keeps it out, and `live` and `bearer` refuse every one the count leaves out.
pub(super) async fn the_count_is_what_live_accepts(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let (mut browsers, mut bearers) = (Vec::new(), Vec::new());

    let alice = alice(&db, &store).await;
    browsers.push(live_session(&db, &alice, T0).await.0.access_token);
    bearers.push(bearer_session(&db, &alice, T0, KEEP).await.1);

    for (username, change, restriction) in [
        (
            "frank",
            "must_change_password",
            Restriction::MustChangePassword,
        ),
        ("grace", "access_review_due", Restriction::ReviewAccess),
    ] {
        browsers.push(restricted_session(&db, &store, username, change, restriction).await);
    }

    // Ending exactly at T0. Its access token has expired by then, so `live` can't be asked.
    let _ending = live_session(&db, &alice, before_t0(LIFETIMES.refresh)).await;
    bearers.push(
        bearer_session(&db, &alice, before_t0(BEARER_LIFETIME), KEEP)
            .await
            .1,
    );

    let (pair, signed_out) = live_session(&db, &alice, T0).await;
    revoke(&db, &store, alice.id(), signed_out.session()).await;
    browsers.push(pair.access_token);
    let (invalidated, token) = bearer_session(&db, &alice, T0, KEEP).await;
    revoke(&db, &store, alice.id(), &invalidated).await;
    bearers.push(token);

    for (username, change) in [
        ("bobby", "session_version = session_version + 1"),
        ("carol", "deleted_at = updated_at"),
        ("david", "status = 'disabled'"),
        ("erinn", "email_standing = 'awaiting_activation'"),
    ] {
        let account = create_with(&db, &store, username, &format!("{username}@example.com"))
            .await
            .account();
        browsers.push(live_session(&db, &account, T0).await.0.access_token);
        bearers.push(bearer_session(&db, &account, T0, KEEP).await.1);
        execute(
            &db,
            &format!("UPDATE {TABLE} SET {change} WHERE id = {}", account.id()),
        )
        .await;
    }

    assert_eq!(
        accepted(&sessions_at(&db, T0).await, &browsers, &bearers).await,
        (3, 1),
        "`live` accepts alice's session and the two restricted ones, `bearer` alice's"
    );
    assert_eq!(counted(&db, T0).await, (3, 1), "counted as they accept");
    let before = T0.checked_sub(1).expect("in range");
    assert_eq!(
        accepted(&sessions_at(&db, before).await, &[], &bearers)
            .await
            .1,
        2,
        "`bearer` accepts the bearer session ending at T0 a second before"
    );
    assert_eq!(
        counted(&db, before).await,
        (4, 2),
        "the sessions ending at T0 are live a second before, as `is_live` has it"
    );
    close(database, db).await;
}
