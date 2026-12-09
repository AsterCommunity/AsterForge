//! The session store: issued sessions are live until they end, refresh rotates on the row with
//! one grace window, revokes end one, the others or this one, and the cleanup deletes only what
//! ended.

use std::num::NonZeroU32;

use aster_forge_auth::accounts::{REFRESH_REUSE_GRACE, Refresh, RefreshRefusal, SessionInfo};

use super::*;

/// Whether `access_token` still has a live session, checked at `now`.
async fn is_live(db: &DatabaseConnection, access_token: &str, now: i64) -> bool {
    sessions_at(db, now)
        .await
        .live(access_token)
        .await
        .expect("read")
        .is_some()
}

/// A refresh of `refresh_token` at `now`, in its own transaction.
async fn refresh_at(db: &DatabaseConnection, refresh_token: &str, now: i64) -> Refresh {
    sessions_at(db, now)
        .await
        .refresh(refresh_token, LIFETIMES)
        .await
        .expect("refresh")
}

/// The live sessions of `account`, at `now`.
async fn listed(db: &DatabaseConnection, account: AccountId, now: i64) -> Vec<SessionInfo> {
    sessions_at(db, now)
        .await
        .list_in(db, account)
        .await
        .expect("list")
}

/// The grace window in whole seconds.
fn grace() -> i64 {
    <i64 as TryFrom<u64>>::try_from(REFRESH_REUSE_GRACE.as_secs()).expect("seconds")
}

/// An issued session is live until its refresh expiry, a version bump, or the account's disabling
/// ends it; each ends it at the next request.
pub(super) async fn a_session_is_live_until_it_ends(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let (tokens, live) = live_session(&db, &alice, T0).await;
    assert_eq!(live.account().id(), alice.id());
    assert_eq!(live.restriction(), Restriction::None);
    assert!(is_live(&db, &tokens.access_token, T0).await, "issued");
    assert_eq!(
        listed(&db, alice.id(), T0).await.len(),
        1,
        "listed for the device list"
    );
    assert!(
        !is_live(&db, &tokens.access_token, T0 + 61).await,
        "the access token expired"
    );

    let (expiring, _) = live_session(&db, &alice, T0).await;
    let after_refresh_expiry = T0 + LIFETIMES.refresh.get::<i64>();
    let sessions = sessions_at(&db, after_refresh_expiry).await;
    assert!(
        matches!(
            sessions
                .refresh(&expiring.refresh_token, LIFETIMES)
                .await
                .expect("refresh"),
            Refresh::Refused(RefreshRefusal::Invalid)
        ),
        "a refresh token past its expiry"
    );

    bump(&db, &store, alice.id()).await;
    assert!(
        !is_live(&db, &tokens.access_token, T0).await,
        "sessions ended"
    );
    assert!(
        listed(&db, alice.id(), T0).await.is_empty(),
        "the bump revoked every live row"
    );
    let moved = locked(&db, &store, alice.id()).await.expect("live");
    let (again, _) = live_session(&db, &moved, T0).await;
    execute(
        &db,
        &format!(
            "UPDATE {TABLE} SET status = 'disabled' WHERE id = {}",
            alice.id()
        ),
    )
    .await;
    assert!(
        !is_live(&db, &again.access_token, T0).await,
        "a disabled account"
    );
    close(database, db).await;
}

/// The refresh rotates on the row. Within the grace window a refresh with the token it replaced
/// gets the same pair again, at its end too; one second later it revokes this session only.
pub(super) async fn refresh_rotates_with_one_grace_window(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let (first, _) = live_session(&db, &alice, T0).await;
    let (other, _) = live_session(&db, &alice, T0).await;

    let rotated_at = T0 + 100;
    let Refresh::Rotated(second) = refresh_at(&db, &first.refresh_token, rotated_at).await else {
        panic!("the current token rotates");
    };
    let second = second.into_tokens();
    assert_ne!(second.refresh_jti, first.refresh_jti, "a new refresh id");
    assert!(is_live(&db, &second.access_token, rotated_at).await);

    let Refresh::Rotated(again) = refresh_at(&db, &first.refresh_token, rotated_at + grace()).await
    else {
        panic!("the replaced token within the grace window");
    };
    let again = again.into_tokens();
    assert_eq!(
        (&again.access_token, &again.refresh_token),
        (&second.access_token, &second.refresh_token),
        "the same pair again, at the end of the window"
    );

    assert!(
        matches!(
            refresh_at(&db, &first.refresh_token, rotated_at + grace() + 1).await,
            Refresh::Refused(RefreshRefusal::Reused)
        ),
        "a second after the window: reuse"
    );
    assert!(
        !is_live(&db, &second.access_token, rotated_at + grace() + 1).await,
        "this session is revoked"
    );
    assert!(
        matches!(
            refresh_at(&db, &second.refresh_token, rotated_at + grace() + 1).await,
            Refresh::Refused(RefreshRefusal::Ended)
        ),
        "and refreshes nothing any more"
    );
    assert!(
        is_live(&db, &other.access_token, T0).await,
        "the account's other session stays live"
    );
    close(database, db).await;
}

/// Sign out one device, all others, or this one: each revokes exactly those rows.
pub(super) async fn revokes_end_one_the_others_or_this_one(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let (this, this_live) = live_session(&db, &alice, T0).await;
    let (second, _) = live_session(&db, &alice, T0).await;
    let (third, third_live) = live_session(&db, &alice, T0).await;
    let proof = SessionProof::new(&this_live).expect("a proof");
    let sessions = sessions_at(&db, T0).await;

    let revoked = with_transaction(&AuthConnection::new(&db), async |auth| {
        let AccountLock::Held(held) = store.lock(auth, alice.id()).await? else {
            panic!("live");
        };
        sessions.revoke_in(&held, third_live.session()).await
    })
    .await
    .expect("revoke one");
    assert!(revoked, "a live session");
    assert!(!is_live(&db, &third.access_token, T0).await, "that one");
    assert!(is_live(&db, &second.access_token, T0).await);

    let others = with_transaction(&AuthConnection::new(&db), async |auth| {
        let SessionLock::Held(held, live) = store.lock_session(auth, &proof, Recency::Any).await?
        else {
            panic!("live");
        };
        sessions.revoke_others_in(&held, &live).await
    })
    .await
    .expect("revoke others");
    assert_eq!(others, 1, "only the second one was still live");
    assert!(!is_live(&db, &second.access_token, T0).await);
    assert!(is_live(&db, &this.access_token, T0).await, "this one stays");

    let signed_out = with_transaction(&AuthConnection::new(&db), async |auth| {
        let SessionLock::Held(held, live) = store.lock_session(auth, &proof, Recency::Any).await?
        else {
            panic!("live");
        };
        sessions.sign_out_in(&held, &live).await
    })
    .await
    .expect("sign out");
    assert!(signed_out);
    assert!(!is_live(&db, &this.access_token, T0).await, "signed out");
    assert_eq!(
        in_session(&db, &store, &proof, Recency::Any).await,
        None,
        "its proof acts for nothing"
    );
    close(database, db).await;
}

/// The cleanup deletes revoked and expired rows only, up to its limit.
pub(super) async fn the_cleanup_deletes_only_what_ended(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let (live, _) = live_session(&db, &alice, T0).await;
    let (_, revoked_live) = live_session(&db, &alice, T0).await;
    let (_expired, _) = live_session(&db, &alice, T0 - 100_000).await;
    let sessions = sessions_at(&db, T0).await;
    with_transaction(&AuthConnection::new(&db), async |auth| {
        let AccountLock::Held(held) = store.lock(auth, alice.id()).await? else {
            panic!("live");
        };
        sessions.revoke_in(&held, revoked_live.session()).await
    })
    .await
    .expect("revoke");
    let deleted = sessions
        .delete_expired(NonZeroU32::new(100).expect("limit"))
        .await
        .expect("cleanup");
    assert_eq!(deleted, 2, "the revoked and the expired one");
    assert!(
        is_live(&db, &live.access_token, T0).await,
        "the live one stays"
    );
    assert_eq!(
        scalar::<i64>(
            &db,
            &format!("SELECT COUNT(*) FROM {}", aster_forge_auth::SESSIONS_TABLE)
        )
        .await,
        Some(1)
    );
    close(database, db).await;
}

/// Two refreshes of one token at once (two tabs, a retry) on `PostgreSQL` and `MySQL`: both get the
/// same pair, and nothing is revoked.
#[cfg(feature = "database-container-tests")]
pub(super) async fn concurrent_refreshes_get_one_pair(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let (first, _) = live_session(&db, &alice, T0).await;
    let connections = independent_connections(&database, 2).await;
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let tasks: Vec<_> = connections
        .into_iter()
        .map(|connection| {
            let (barrier, token) = (barrier.clone(), first.refresh_token.clone());
            tokio::spawn(async move {
                let sessions = sessions_at(&connection, T0 + 5).await;
                barrier.wait().await;
                let refreshed = sessions.refresh(&token, LIFETIMES).await.expect("refresh");
                connection.close().await.expect("close");
                refreshed
            })
        })
        .collect();
    let mut pairs = Vec::new();
    for task in tasks {
        let Refresh::Rotated(issued) = task.await.expect("task") else {
            panic!("both refresh");
        };
        pairs.push(issued.into_tokens());
    }
    assert_eq!(
        (&pairs[0].access_token, &pairs[0].refresh_token),
        (&pairs[1].access_token, &pairs[1].refresh_token),
        "one pair"
    );
    assert!(
        is_live(&db, &pairs[0].access_token, T0 + 5).await,
        "nothing revoked"
    );
    close(database, db).await;
}

/// A cleanup over an account's ended rows while a version bump holds its live rows, on
/// `PostgreSQL` and `MySQL`: both finish, and nothing deadlocks.
#[cfg(feature = "database-container-tests")]
pub(super) async fn the_cleanup_and_a_bump_never_wait_for_each_other(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    for at in [T0 - 100_000, T0 - 99_000, T0] {
        live_session(&db, &alice, at).await;
    }
    let mut connections = independent_connections(&database, 2).await;
    let cleaner = connections.pop().expect("cleaner");
    let bumper = connections.pop().expect("bumper");
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let bumping = tokio::spawn({
        let (store, barrier) = (store.clone(), barrier.clone());
        async move {
            barrier.wait().await;
            bump(&bumper, &store, alice.id()).await;
            bumper.close().await.expect("close");
        }
    });
    let sessions = sessions_at(&cleaner, T0).await;
    barrier.wait().await;
    let deleted = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        sessions.delete_expired(NonZeroU32::new(100).expect("limit")),
    )
    .await
    .expect("no deadlock")
    .expect("cleanup");
    tokio::time::timeout(std::time::Duration::from_secs(20), bumping)
        .await
        .expect("no deadlock")
        .expect("bump");
    assert!(deleted >= 2, "the expired rows went");
    cleaner.close().await.expect("close");
    close(database, db).await;
}
