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
    assert!(revoked, "a live session");
}

/// How many of `browsers` (access tokens) and `bearers` (launcher tokens) `sessions` accepts.
async fn accepted(sessions: &Sessions, browsers: &[String], bearers: &[String]) -> (u64, u64) {
    let mut accepted = (0, 0);
    for token in browsers {
        if sessions.live(token).await.expect("live").is_some() {
            accepted.0 += 1;
        }
    }
    for token in bearers {
        if sessions.bearer(token).await.expect("bearer").is_some() {
            accepted.1 += 1;
        }
    }
    accepted
}

/// Both counts at `now`: browser, bearer.
async fn counted(db: &DatabaseConnection, now: i64) -> (u64, u64) {
    let sessions = sessions_at(db, now).await;
    (
        sessions
            .count_live(SessionCredential::Browser)
            .await
            .expect("count"),
        sessions
            .count_live(SessionCredential::Bearer)
            .await
            .expect("count"),
    )
}

/// One live session of each kind is counted, under its own kind; besides it there is one of
/// each kind that ended exactly at the count (and is counted a second before), one revoked, and
/// one of each account that changed one thing: its version moved (without its rows revoked,
/// which only raw SQL does, so the version alone decides), it was deleted, disabled, or is
/// awaiting activation. Each case differs from a live session in one clause, so each clause
/// alone keeps it out, and `live` and `bearer` refuse every one the count leaves out.
pub(super) async fn the_count_is_what_live_accepts(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let (mut browsers, mut bearers) = (Vec::new(), Vec::new());

    let alice = alice(&db, &store).await;
    browsers.push(live_session(&db, &alice, T0).await.0.access_token);
    bearers.push(bearer_session(&db, &alice, T0, KEEP).await.1);

    // Ending exactly at T0. Its access token has expired by then, so `live` can't be asked.
    let _ending = live_session(&db, &alice, T0 - LIFETIMES.refresh.get::<i64>()).await;
    bearers.push(
        bearer_session(&db, &alice, T0 - BEARER_LIFETIME.get::<i64>(), KEEP)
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
        let account = create_with(
            &db,
            &store,
            username,
            &format!("{username}@example.com"),
            NewStanding::Assumed,
        )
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
        (1, 1),
        "`live` and `bearer` accept alice's live pair only"
    );
    assert_eq!(counted(&db, T0).await, (1, 1), "counted as they accept");
    assert_eq!(
        counted(&db, T0 - 1).await,
        (2, 2),
        "the sessions ending at T0 are live a second before, as `is_live` has it"
    );
    close(database, db).await;
}
