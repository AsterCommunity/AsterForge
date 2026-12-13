//! The session store: its signer and verifier agree at startup, issued sessions are live until
//! they end, refresh rotates on the row with one grace window, revokes end one, the others or this
//! one, and the cleanup deletes only what ended, with the product's extras, holding no one up.
#![expect(
    clippy::arithmetic_side_effects,
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use std::num::NonZeroU32;

use aster_forge_auth::sessions::{
    ForeignKeyAction, REFRESH_REUSE_GRACE, Refresh, RefreshRefusal, SessionInfo,
    SessionsConnectError,
};
#[cfg(feature = "test-support")]
use aster_forge_db::testing::interleave::Scenario;
#[cfg(feature = "database-container-tests")]
use aster_forge_db::testing::lock_wait::short_lock_waits;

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

/// The session tokens are signed with the verifier's key and domain, so the two can't disagree;
/// a key too short for the domain's algorithm refuses to start.
#[test]
fn a_key_too_short_for_the_algorithm_is_refused() {
    let verifier = |domain| {
        JwtVerifier::new(
            JwtKey::hmac([7; 32]).expect("key"),
            domain,
            JwtLeeway::secs::<0>(),
            Arc::new(ManualClock::new(at(T0))),
        )
    };
    assert!(
        SessionTokens::new(verifier(jwt_domain())).is_ok(),
        "a 32-byte key for HS256"
    );
    assert!(
        SessionTokens::new(verifier(jwt_domain().with_algorithm(JwtAlgorithm::Hs512))).is_err(),
        "a 32-byte key for HS512"
    );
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

/// A refresh with the replaced token, read on a clock behind the rotation's (another instance, a
/// step back), gets the same pair: a negative age saturates to zero, inside the window.
pub(super) async fn a_clock_behind_the_rotation_is_inside_the_window(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let (first, _) = live_session(&db, &alice, T0).await;
    let rotated_at = T0 + 100;
    let Refresh::Rotated(second) = refresh_at(&db, &first.refresh_token, rotated_at).await else {
        panic!("the current token rotates");
    };
    let second = second.into_tokens();
    let Refresh::Rotated(again) =
        refresh_at(&db, &first.refresh_token, rotated_at - 3 * grace()).await
    else {
        panic!("a clock behind the rotation is inside the window, not reuse");
    };
    let again = again.into_tokens();
    assert_eq!(
        (&again.access_token, &again.refresh_token),
        (&second.access_token, &second.refresh_token),
        "the same pair again"
    );
    assert!(
        is_live(&db, &second.access_token, rotated_at).await,
        "nothing revoked"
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
    let bob = create_with(&db, &store, "bobby", "bob@example.com")
        .await
        .account();
    let (bobs, _) = live_session(&db, &bob, T0).await;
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
    assert_eq!(revoked, Revocation::Revoked, "a live session");
    assert!(!is_live(&db, &third.access_token, T0).await, "that one");
    assert!(is_live(&db, &second.access_token, T0).await);

    let others = with_transaction(&AuthConnection::new(&db), async |auth| {
        let SessionLock::Held(held) = store.lock_session(auth, &proof, Recency::Any).await? else {
            panic!("live");
        };
        sessions.revoke_others_in(&held).await
    })
    .await
    .expect("revoke others");
    assert!(
        is_live(&db, &bobs.access_token, T0).await,
        "another account's session stays"
    );
    assert_eq!(others, 1, "only the second one was still live");
    assert!(!is_live(&db, &second.access_token, T0).await);
    assert!(is_live(&db, &this.access_token, T0).await, "this one stays");

    let signed_out = with_transaction(&AuthConnection::new(&db), async |auth| {
        let SessionLock::Held(held) = store.lock_session(auth, &proof, Recency::Any).await? else {
            panic!("live");
        };
        sessions.sign_out_in(&held).await
    })
    .await
    .expect("sign out");
    assert_eq!(signed_out, Revocation::Revoked);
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
    let revoked = with_transaction(&AuthConnection::new(&db), async |auth| {
        let AccountLock::Held(held) = store.lock(auth, alice.id()).await? else {
            panic!("live");
        };
        sessions.revoke_in(&held, revoked_live.session()).await
    })
    .await
    .expect("revoke");
    assert_eq!(revoked, Revocation::Revoked);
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

/// A session refreshed between the cleanup's read of its candidates and its delete survives, even
/// when the cleanup's clock is so far ahead that it read the session as expired: the delete checks
/// again, under the account's lock.
#[cfg(feature = "test-support")]
pub(super) async fn a_refresh_during_the_cleanup_survives_clock_skew(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let (tokens, _) = live_session(&db, &alice, T0).await;
    let expiry = T0 + LIFETIMES.refresh.get::<i64>();
    let cleaner = sessions_at(&db, expiry + 100).await;
    let scenario = Scenario::new();
    let selected = scenario.arm("sessions_cleanup.selected").expect("arm");
    let cleanup = scenario.spawn("cleanup", async move {
        cleaner
            .delete_expired(NonZeroU32::new(10).expect("limit"))
            .await
    });
    let paused = selected
        .reached()
        .await
        .expect("the cleanup read the session as expired");
    // Another instance, its clock 150 seconds behind the cleanup's, refreshes the session.
    let Refresh::Rotated(rotated) = refresh_at(&db, &tokens.refresh_token, expiry - 50).await
    else {
        panic!("live on the refreshing instance's clock");
    };
    paused.release();
    assert_eq!(
        cleanup.join().await.expect("cleanup").expect("delete"),
        0,
        "the refreshed session is not the one it read as expired"
    );
    assert!(
        is_live(&db, &rotated.into_tokens().access_token, expiry - 50).await,
        "the refreshed session stays live"
    );
    close(database, db).await;
}

/// Products' per-session extras keyed `ON DELETE CASCADE` go with their session; a key into the
/// sessions or pending sign-in table that does not cascade refuses the session store's start,
/// naming the table and the constraint.
pub(super) async fn extras_go_with_their_session(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let (live, live_request) = live_session(&db, &alice, T0).await;
    let (_, ended) = live_session(&db, &alice, T0).await;
    let column = match db.get_database_backend() {
        DatabaseBackend::MySql => "VARCHAR(64) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin",
        _ => "VARCHAR(64)",
    };
    let extras_table = |name: &str, action: &str| {
        format!(
            "CREATE TABLE {name} (session_id {column} NOT NULL PRIMARY KEY, CONSTRAINT fk_{name} \
             FOREIGN KEY (session_id) REFERENCES {} (id) ON DELETE {action})",
            aster_forge_auth::SESSIONS_TABLE
        )
    };
    execute(&db, &extras_table("product_extras", "CASCADE")).await;
    let sessions = sessions_at(&db, T0).await;
    for session in [live_request.session(), ended.session()] {
        execute(
            &db,
            &format!(
                "INSERT INTO product_extras (session_id) VALUES ('{}')",
                session.as_str()
            ),
        )
        .await;
    }
    let revoked = with_transaction(&AuthConnection::new(&db), async |auth| {
        let AccountLock::Held(held) = store.lock(auth, alice.id()).await? else {
            panic!("live");
        };
        sessions.revoke_in(&held, ended.session()).await
    })
    .await
    .expect("revoke");
    assert_eq!(revoked, Revocation::Revoked);
    assert_eq!(
        sessions
            .delete_expired(NonZeroU32::new(10).expect("limit"))
            .await
            .expect("cleanup"),
        1
    );
    assert_eq!(
        scalar::<String>(&db, "SELECT session_id FROM product_extras").await,
        Some(live_request.session().as_str().to_owned()),
        "the ended session's extras went with it"
    );
    assert!(is_live(&db, &live.access_token, T0).await);

    execute(&db, &extras_table("product_restricted", "RESTRICT")).await;
    let ready = migrate(&db, Arc::new(ManualClock::new(at(T0))))
        .await
        .expect("migrate");
    let refused = Sessions::connect(&ready, session_tokens(T0)).await;
    let Err(SessionsConnectError::ExtrasNotCascading {
        table,
        constraint,
        on_delete,
    }) = refused
    else {
        panic!("a key that does not cascade refuses the start: {refused:?}");
    };
    let named = match db.get_database_backend() {
        // `SQLite`'s keys have no names: the referencing column.
        DatabaseBackend::Sqlite => "session_id",
        _ => "fk_product_restricted",
    };
    assert_eq!(
        (table.as_str(), constraint.as_str(), on_delete),
        ("product_restricted", named, ForeignKeyAction::Restrict),
        "the table, the constraint and its action"
    );

    execute(&db, "DROP TABLE product_restricted").await;
    execute(
        &db,
        &format!(
            "CREATE TABLE product_pending_extras (pending_id {column} NOT NULL PRIMARY KEY, \
             CONSTRAINT fk_product_pending_extras FOREIGN KEY (pending_id) REFERENCES {} (id) \
             ON DELETE RESTRICT)",
            aster_forge_auth::PENDING_SIGN_INS_TABLE
        ),
    )
    .await;
    let refused = Sessions::connect(&ready, session_tokens(T0)).await;
    assert!(
        matches!(
            &refused,
            Err(SessionsConnectError::ExtrasNotCascading { table, .. })
                if table.as_str() == "product_pending_extras"
        ),
        "a pending sign-in's extras must cascade too: {refused:?}"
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
    let [first, second] = pairs.as_slice() else {
        panic!("two refreshes");
    };
    assert_eq!(
        (&first.access_token, &first.refresh_token),
        (&second.access_token, &second.refresh_token),
        "one pair"
    );
    assert!(
        is_live(&db, &first.access_token, T0 + 5).await,
        "nothing revoked"
    );
    close(database, db).await;
}

/// A cleanup over an account's ended rows while a version bump holds the account, on
/// `PostgreSQL` and `MySQL`: both finish without waiting for each other.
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
    let again = sessions
        .delete_expired(NonZeroU32::new(100).expect("limit"))
        .await
        .expect("cleanup");
    assert_eq!(
        deleted + again,
        3,
        "the two expired rows and the bumped one go, now or on the next run (an account the bump \
         held is skipped)"
    );
    cleaner.close().await.expect("close");
    close(database, db).await;
}

/// While a cleanup batch holds its transaction (paused after its delete) on `PostgreSQL` and
/// `MySQL`, another account's refresh and a new sign-in don't wait for it: the batch locks only
/// its accounts and their ended rows, by key, no live row and no range.
#[cfg(feature = "database-container-tests")]
pub(super) async fn a_cleanup_batch_holds_no_other_accounts_sessions(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let bob = create_with(&db, &store, "bobby", "bob@example.com")
        .await
        .account();
    for at in [T0 - 100_000, T0 - 99_000, T0 - 98_000] {
        live_session(&db, &alice, at).await;
    }
    let (bobs, _) = live_session(&db, &bob, T0).await;
    let mut connections = independent_connections(&database, 2).await;
    let cleaner_db = connections.pop().expect("cleaner");
    let contender = connections.pop().expect("contender");
    short_lock_waits(&contender)
        .await
        .expect("short lock waits");
    let contender_sessions = sessions_at(&contender, T0 + 5).await;
    let cleaner = sessions_at(&cleaner_db, T0).await;
    let scenario = Scenario::new();
    let deleted = scenario.arm("sessions_cleanup.deleted").expect("arm");
    let cleanup = scenario.spawn("cleanup", async move {
        cleaner
            .delete_expired(NonZeroU32::new(100).expect("limit"))
            .await
    });
    let paused = deleted
        .reached()
        .await
        .expect("the batch deleted and holds its transaction");
    assert!(
        matches!(
            contender_sessions
                .refresh(&bobs.refresh_token, LIFETIMES)
                .await
                .expect("another account's refresh doesn't wait for the cleanup batch"),
            Refresh::Rotated(_)
        ),
        "bob's refresh"
    );
    live_session(&contender, &bob, T0 + 5).await;
    paused.release();
    assert_eq!(
        cleanup.join().await.expect("cleanup").expect("delete"),
        3,
        "alice's expired rows"
    );
    contender.close().await.expect("close");
    cleaner_db.close().await.expect("close");
    close(database, db).await;
}

/// A revocation of an account's other sessions (`revoke_others_in`), its transaction still open,
/// holds no other account's sessions: on `PostgreSQL` and `MySQL`, with short lock waits, the other
/// account's new sign-in doesn't wait for it, whichever side of the revoking account's id the
/// other's falls. The sessions go one full key at a time in key order (#543), so on `MySQL` no scan
/// of the account's index locks the gap beside its entries, where the other account's row goes.
#[cfg(feature = "database-container-tests")]
pub(super) async fn a_revocation_holds_no_other_accounts_sessions(backend: Backend) {
    revocation_beside(backend, Side::AliceRevokes).await;
    revocation_beside(backend, Side::BobRevokes).await;
}

/// Which account revokes while the other signs in.
#[cfg(feature = "database-container-tests")]
#[derive(Clone, Copy, Debug)]
enum Side {
    /// Alice (the lower id) revokes, Bob signs in.
    AliceRevokes,
    /// Bob (the higher id) revokes, Alice signs in.
    BobRevokes,
}

/// The revoking account revokes its other sessions and keeps its transaction open while the other
/// signs in: the sign-in must not wait.
#[cfg(feature = "database-container-tests")]
async fn revocation_beside(backend: Backend, side: Side) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let bob = create_with(&db, &store, "bobby", "bob@example.com")
        .await
        .account();
    let (revoking, other) = match side {
        Side::AliceRevokes => (alice, bob),
        Side::BobRevokes => (bob, alice),
    };
    let (_this, this_live) = live_session(&db, &revoking, T0).await;
    for _ in 0..2 {
        live_session(&db, &revoking, T0).await;
    }
    let proof = SessionProof::new(&this_live).expect("a proof");
    let mut connections = independent_connections(&database, 2).await;
    let contender = connections.pop().expect("contender");
    let holder = connections.pop().expect("holder");
    short_lock_waits(&contender)
        .await
        .expect("short lock waits");
    let sessions = sessions_at(&holder, T0).await;
    let (revoked, revoked_rx) = tokio::sync::oneshot::channel();
    let (release, released) = tokio::sync::oneshot::channel::<()>();
    let holdings = async {
        with_transaction(&AuthConnection::new(&holder), async |auth| {
            let SessionLock::Held(held) = store.lock_session(auth, &proof, Recency::Any).await?
            else {
                panic!("live");
            };
            let others = sessions.revoke_others_in(&held).await?;
            revoked.send(()).expect("the contender waits for it");
            released.await.expect("released");
            Ok::<_, AccountStoreError>(others)
        })
        .await
    };
    let others = async {
        revoked_rx
            .await
            .expect("the revoking account revoked its other sessions");
        // With short lock waits, a sign-in that waits for the revocation fails its issue (a lock
        // wait timeout) and the test with it.
        live_session(&contender, &other, T0 + 5).await;
        release.send(()).expect("the revoking transaction waits");
    };
    let (holdings, ()) = tokio::join!(holdings, others);
    assert_eq!(holdings.expect("the revocation commits"), 2, "{side:?}");
    contender.close().await.expect("close");
    holder.close().await.expect("close");
    close(database, db).await;
}
