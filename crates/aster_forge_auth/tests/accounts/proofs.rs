//! The proofs: which tokens make which session proof, and the password as a first factor.
#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use aster_forge_auth::credentials::{
    Admission, CredentialAttempt, CredentialOutcome, CredentialVerifier, LoginBackoff,
};
use aster_forge_auth::sessions::{
    AccessReviewProof, PasswordChangeProof, Refresh, SessionProofError,
};
use aster_forge_utils::time::TimeSource;
use aster_forge_validation::identity::login::LoginIdentifier;

use super::*;

/// `value` as a request's resolved client address (no trusted proxies: the peer is the client).
fn client(value: &str) -> aster_forge_utils::net::ClientAddress {
    aster_forge_utils::net::TrustedProxies::default().client_address(value.parse().unwrap(), [])
}

/// Which proof each restriction makes, as (session, password change, access review).
const ALLOWED: [(Restriction, [bool; 3]); 3] = [
    (Restriction::None, [true, true, true]),
    (Restriction::MustChangePassword, [false, true, false]),
    (Restriction::ReviewAccess, [false, false, true]),
];

/// Sets the stored restriction of every session of `account` (the reset sets `ReviewAccess`,
/// which no flow of this crate does yet).
async fn restrict(db: &DatabaseConnection, account: AccountId, name: &str) {
    execute(
        db,
        &format!(
            "UPDATE {} SET restriction = '{name}' WHERE account_id = {account}",
            aster_forge_auth::SESSIONS_TABLE
        ),
    )
    .await;
}

/// The three proofs of `live`, as the account they prove or the refusal.
fn proofs(live: &LiveRequest) -> [Result<AccountId, SessionProofError>; 3] {
    [
        SessionProof::new(live).map(|proof| proof.account()),
        PasswordChangeProof::new(live).map(|proof| proof.account()),
        AccessReviewProof::new(live).map(|proof| proof.account()),
    ]
}

/// Each proof takes the live session of an access token, with only the restrictions it allows;
/// a refresh token, a token of an ended session and one of a disabled account make no live
/// request at all.
pub(super) async fn session_proofs_take_only_what_they_allow(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let (tokens, _) = live_session(&db, &alice, T0).await;
    let sessions = sessions_at(&db, T0).await;
    for (restriction, allowed) in ALLOWED {
        let name = match restriction {
            Restriction::None => "none",
            Restriction::MustChangePassword => "must_change_password",
            Restriction::ReviewAccess => "review_access",
        };
        restrict(&db, alice.id(), name).await;
        let live = sessions
            .live(&tokens.access_token)
            .await
            .expect("read")
            .expect("live");
        assert_eq!(live.restriction(), restriction, "read from the row");
        for (made, allowed) in proofs(&live).into_iter().zip(allowed) {
            let expected = if allowed {
                Ok(alice.id())
            } else {
                Err(SessionProofError::Restricted(restriction))
            };
            assert_eq!(made, expected, "{restriction:?}");
        }
    }
    assert!(
        sessions
            .live(&tokens.refresh_token)
            .await
            .expect("read")
            .is_none(),
        "a refresh token is no access token"
    );
    bump(&db, &store, alice.id()).await;
    assert!(
        sessions
            .live(&tokens.access_token)
            .await
            .expect("read")
            .is_none(),
        "sessions ended"
    );
    close(database, db).await;
}

/// Recency is the session's sign-in, kept on its row, not the token's issue time, which every
/// refresh renews. A session refreshed an hour after signing in is live, but not recent.
pub(super) async fn a_refreshed_session_is_as_recent_as_its_sign_in(backend: Backend) {
    let (database, db, store, clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let (tokens, _) = live_session(&db, &alice, T0).await;
    let refreshed_at = T0 + 3_600;
    clock.set(at(refreshed_at));
    let later = sessions_at(&db, refreshed_at).await;
    let Refresh::Rotated(rotated) = later
        .refresh(&tokens.refresh_token, LIFETIMES)
        .await
        .expect("refresh")
    else {
        panic!("the refresh rotates");
    };
    let fresh = rotated.into_tokens();
    let live = later
        .live(&fresh.access_token)
        .await
        .expect("read")
        .expect("live");
    let session = SessionProof::new(&live).expect("a session");
    assert_eq!(
        in_session(&db, &store, &session, Recency::Recent).await,
        None,
        "signed in an hour ago"
    );
    assert!(
        in_session(&db, &store, &session, Recency::Any)
            .await
            .is_some()
    );
    close(database, db).await;
}

/// `find_login_in` is the verifier's lookup: by username or address, live accounts only, and the
/// admitted login is the first factor that issues the session.
pub(super) async fn a_password_passes_through_the_verifier(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let verifier = CredentialVerifier::new(hasher(), LoginBackoff::disabled(), POLICY)
        .await
        .expect("verifier");
    let attempt = |identifier: &'static str, password: &'static str| {
        let (verifier, store, db) = (verifier.clone(), store.clone(), db.clone());
        async move {
            verifier
                .verify(
                    CredentialAttempt {
                        identifier,
                        password,
                        source: client("192.0.2.1"),
                    },
                    |identifier: &LoginIdentifier| {
                        let identifier = identifier.clone();
                        async move { store.find_login_in(&db, &identifier).await }
                    },
                )
                .await
                .expect("verify")
        }
    };
    for login in ["alice", "ALICE", "Alice@Example.com"] {
        let CredentialOutcome::Accepted(credential) = attempt(login, "pw").await else {
            panic!("{login} with the right password");
        };
        let Admission::Admitted(admitted) =
            verifier.admit(credential, &store).await.expect("admit")
        else {
            panic!("{login}: alice may sign in");
        };
        assert_eq!(admitted.account().account(), &alice);
        let factor = FirstFactor::password(&admitted);
        assert_eq!(
            factor,
            FirstFactor::passkey(&alice, PasskeyVerification::PresenceOnly),
            "a password is one factor, as a passkey with presence only is"
        );
        assert_ne!(
            factor,
            FirstFactor::passkey(&alice, PasskeyVerification::UserVerified),
            "a passkey with user verification is two"
        );
        assert_eq!(signed_in(&db, &store, &factor).await, Some(alice.clone()));
    }
    assert!(matches!(
        attempt("alice", "wrong").await,
        CredentialOutcome::Rejected(_)
    ));
    mark_deleted(&db, alice.id()).await;
    for login in ["alice", "alice@example.com"] {
        assert!(
            matches!(attempt(login, "pw").await, CredentialOutcome::Rejected(_)),
            "{login}: a deleted account is unknown"
        );
    }
    close(database, db).await;
}

/// At sign-in an account that may not sign in is absent (47, 2026-12-09): with its right password,
/// one awaiting activation and a disabled one get what an unknown name gets,
/// attempt for attempt, the backoff starting on the same attempt; the right password never resets
/// it. One that may sign in is accepted.
pub(super) async fn an_account_that_may_not_sign_in_is_absent_at_sign_in(backend: Backend) {
    let (database, db, store, clock) = open(backend).await;
    let _alice = alice(&db, &store).await;
    let _aaron = awaiting_activation(&db, &store, "aaron", "aaron@example.com").await;
    let _dennis = create_with(&db, &store, "dennis", "dennis@example.com")
        .await
        .account();
    execute(
        &db,
        &format!("UPDATE {TABLE} SET status = 'disabled' WHERE username = 'dennis'"),
    )
    .await;
    let backoff = LoginBackoff::new(
        Arc::new(aster_forge_cache::MemoryCache::new(
            60,
            aster_forge_cache::CacheMetrics::disabled(),
        )),
        aster_forge_cache::GcraLimiter::new(
            Arc::new(aster_forge_cache::MemoryCache::new(
                60,
                aster_forge_cache::CacheMetrics::disabled(),
            )),
            aster_forge_cache::RedisEvictionPolicy::RequireNoEviction,
            Arc::new(aster_forge_utils::time::SystemClock),
        )
        .await
        .unwrap(),
        aster_forge_utils::reverse_dns::ReverseDns::new("com.example.test.login"),
        aster_forge_auth::credentials::LoginBackoffPolicy::new(
            aster_forge_auth::credentials::DEFAULT_LOGIN_BACKOFF_THRESHOLD,
            aster_forge_auth::credentials::DEFAULT_LOGIN_BACKOFF_WINDOW,
            aster_forge_auth::credentials::DEFAULT_LOGIN_BACKOFF_INITIAL_DELAY,
            aster_forge_auth::credentials::DEFAULT_LOGIN_BACKOFF_MAX_DELAY,
            aster_forge_auth::credentials::AttemptBucket {
                limit: aster_forge_cache::GcraLimitConfig::new(
                    std::num::NonZeroU64::MIN,
                    std::num::NonZeroU32::new(1000).unwrap(),
                )
                .unwrap(),
                fallback: aster_forge_cache::GcraFallback::Local,
            },
        )
        .unwrap(),
        clock.clone() as Arc<dyn TimeSource>,
    );
    let verifier = CredentialVerifier::new(hasher(), backoff, POLICY)
        .await
        .expect("verifier");
    let outcomes = async |identifier: &str| {
        let mut seen = Vec::new();
        for _ in 0..4 {
            let outcome = verifier
                .verify(
                    CredentialAttempt {
                        identifier,
                        password: "pw",
                        source: client("192.0.2.1"),
                    },
                    |identifier: &LoginIdentifier| {
                        let (identifier, store, db) =
                            (identifier.clone(), store.clone(), db.clone());
                        async move { store.find_login_in(&db, &identifier).await }
                    },
                )
                .await
                .expect("verify");
            seen.push(match outcome {
                CredentialOutcome::Accepted(_) => "accepted".to_owned(),
                CredentialOutcome::Rejected(rejection) => rejection.reason().as_str().to_owned(),
                CredentialOutcome::Backoff { .. } => "backoff".to_owned(),
            });
        }
        seen
    };
    let unknown = outcomes("nobody").await;
    assert_eq!(
        unknown,
        [
            "unknown_account",
            "unknown_account",
            "unknown_account",
            "backoff"
        ],
        "an unknown name backs off on the fourth attempt"
    );
    for name in ["aaron", "dennis"] {
        assert_eq!(
            outcomes(name).await,
            unknown,
            "{name} with its right password"
        );
    }
    assert_eq!(
        outcomes("alice").await[0],
        "accepted",
        "an account that may sign in is accepted"
    );
    close(database, db).await;
}

/// A restricted session locks only through the proof its restriction allows: a password change
/// through `PasswordChangeProof`, the access review through `AccessReviewProof`, and never through
/// `SessionProof`. A disabled account's session is refused under the lock and makes no live
/// request any more.
pub(super) async fn restricted_sessions_lock_through_their_own_proof(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let (tokens, _) = live_session(&db, &alice, T0).await;
    let sessions = sessions_at(&db, T0).await;
    let live = async || {
        sessions
            .live(&tokens.access_token)
            .await
            .expect("read")
            .expect("live")
    };
    restrict(&db, alice.id(), "must_change_password").await;
    let must_change = live().await;
    assert_eq!(
        SessionProof::new(&must_change),
        Err(SessionProofError::Restricted(
            Restriction::MustChangePassword
        ))
    );
    let change = PasswordChangeProof::new(&must_change).expect("a password change");
    assert_eq!(
        in_session(&db, &store, &change, Recency::Recent).await,
        Some(alice.clone())
    );
    restrict(&db, alice.id(), "review_access").await;
    let review = live().await;
    assert_eq!(
        SessionProof::new(&review),
        Err(SessionProofError::Restricted(Restriction::ReviewAccess))
    );
    let reviewing = AccessReviewProof::new(&review).expect("an access review");
    assert_eq!(
        in_session(&db, &store, &reviewing, Recency::Any).await,
        Some(alice.clone())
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
        in_session(&db, &store, &change, Recency::Any).await,
        None,
        "judged again under the lock"
    );
    assert!(
        sessions
            .live(&tokens.access_token)
            .await
            .expect("read")
            .is_none(),
        "a disabled account makes no live request"
    );
    close(database, db).await;
}
