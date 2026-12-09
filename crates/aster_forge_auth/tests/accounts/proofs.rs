//! The proofs: which tokens make which session proof, and the password as a first factor.

use aster_forge_auth::accounts::{AccessReviewProof, PasswordChangeProof, SessionProofError};
use aster_forge_auth::{
    CredentialAttempt, CredentialOutcome, CredentialVerifier, LoginBackoff, LoginBackoffPolicy,
};
use aster_forge_validation::login::LoginIdentifier;

use super::*;

/// Which proof each restriction makes, as (session, password change, access review).
const ALLOWED: [(Restriction, [bool; 3]); 3] = [
    (Restriction::None, [true, true, true]),
    (Restriction::MustChangePassword, [false, true, false]),
    (Restriction::ReviewAccess, [false, false, true]),
];

/// Each proof takes an access token of the account at its current session version, with only
/// the restrictions it allows; a refresh token, another account's token and a token of an ended
/// session make none.
pub(super) async fn session_proofs_take_only_what_they_allow(backend: Backend) {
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
    let signed_in_at = at(T0);
    let proofs = |token: &VerifiedToken, account: &Account| {
        [
            SessionProof::new(token, account, signed_in_at).map(|proof| proof.account()),
            PasswordChangeProof::new(token, account, signed_in_at).map(|proof| proof.account()),
            AccessReviewProof::new(token, account, signed_in_at).map(|proof| proof.account()),
        ]
    };
    for (restriction, allowed) in ALLOWED {
        let pair = tokens(&alice, restriction, T0);
        let access = verified(&pair.access_token, AuthTokenType::Access, T0);
        assert_eq!(
            access.claims().restriction,
            restriction,
            "the claim round-trips"
        );
        let made = proofs(&access, &alice);
        for (made, allowed) in made.into_iter().zip(allowed) {
            let expected = if allowed {
                Ok(alice.id())
            } else {
                Err(SessionProofError::Restricted)
            };
            assert_eq!(made, expected, "{restriction:?}");
        }
        let refresh = verified(&pair.refresh_token, AuthTokenType::Refresh, T0);
        for made in proofs(&refresh, &alice) {
            assert_eq!(
                made,
                Err(SessionProofError::NotAnAccessToken),
                "{restriction:?}"
            );
        }
        for made in proofs(&access, &bob) {
            assert_eq!(
                made,
                Err(SessionProofError::OtherAccount),
                "{restriction:?}"
            );
        }
    }

    let access = verified(
        &tokens(&alice, Restriction::None, T0).access_token,
        AuthTokenType::Access,
        T0,
    );
    bump(&db, &store, alice.id()).await;
    let current = store
        .find_public_in(&db, access.claims().sub)
        .await
        .expect("find")
        .expect("alice");
    for made in proofs(&access, &current) {
        assert_eq!(made, Err(SessionProofError::Ended));
    }
    close(database, db).await;
}

/// Recency is the session's sign-in, not the token's issue time, which every refresh
/// renews. A token refreshed an hour after signing in proves a session, but not a recent one.
pub(super) async fn a_refreshed_session_is_as_recent_as_its_sign_in(backend: Backend) {
    let (database, db, store, clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let refreshed_at = T0 + 3_600;
    clock.set(at(refreshed_at));
    let refreshed = tokens(&alice, Restriction::None, refreshed_at);
    let access = verified(&refreshed.access_token, AuthTokenType::Access, refreshed_at);
    assert_eq!(access.claims().iat, refreshed_at, "a fresh token");
    let session = SessionProof::new(&access, &alice, at(T0)).expect("a session");
    assert_eq!(
        in_session(&db, &store, &session, Recency::Recent).await,
        None
    );
    assert!(
        in_session(&db, &store, &session, Recency::Any)
            .await
            .is_some()
    );
    let again = SessionProof::new(&access, &alice, at(refreshed_at - 60)).expect("a session");
    assert!(
        in_session(&db, &store, &again, Recency::Recent)
            .await
            .is_some(),
        "signed in again a minute ago"
    );
    close(database, db).await;
}

/// `find_login_in` is the verifier's lookup: by username or address, live accounts only, and the
/// accepted credential is the first factor that issues the session.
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
                        source: "192.0.2.1".parse().expect("address"),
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
        assert_eq!(credential.account().account(), &alice);
        let factor = FirstFactor::password(&credential);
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
/// one awaiting activation, one awaiting a claim and a disabled one get what an unknown name gets,
/// attempt for attempt, the backoff starting on the same attempt; the right password never resets
/// it. One that may sign in is accepted.
pub(super) async fn an_account_that_may_not_sign_in_is_absent_at_sign_in(backend: Backend) {
    let (database, db, store, clock) = open(backend).await;
    let _alice = alice(&db, &store).await;
    for (username, standing) in [
        ("aaron", NewStanding::AwaitingActivation),
        ("claire", NewStanding::Assumed),
        ("dennis", NewStanding::Assumed),
    ] {
        let _made = create_with(
            &db,
            &store,
            username,
            &format!("{username}@example.com"),
            standing,
        )
        .await
        .account();
    }
    execute(
        &db,
        &format!("UPDATE {TABLE} SET email_standing = 'awaiting_claim' WHERE username = 'claire'"),
    )
    .await;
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
        "test-login",
        LoginBackoffPolicy::default(),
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
                        source: "192.0.2.1".parse().expect("address"),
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
    for name in ["aaron", "claire", "dennis"] {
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
/// `SessionProof`. A disabled account makes no proof at all.
pub(super) async fn restricted_sessions_lock_through_their_own_proof(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let token = |restriction| {
        verified(
            &tokens(&alice, restriction, T0).access_token,
            AuthTokenType::Access,
            T0,
        )
    };
    let must_change = token(Restriction::MustChangePassword);
    assert_eq!(
        SessionProof::new(&must_change, &alice, at(T0)),
        Err(SessionProofError::Restricted)
    );
    let change = PasswordChangeProof::new(&must_change, &alice, at(T0)).expect("a password change");
    assert_eq!(
        in_session(&db, &store, &change, Recency::Recent).await,
        Some(alice.clone())
    );
    let review = token(Restriction::ReviewAccess);
    assert_eq!(
        SessionProof::new(&review, &alice, at(T0)),
        Err(SessionProofError::Restricted)
    );
    let reviewing = AccessReviewProof::new(&review, &alice, at(T0)).expect("an access review");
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
    let disabled = store
        .find_in(&db, alice.id())
        .await
        .expect("find")
        .expect("a live account");
    let full = token(Restriction::None);
    assert_eq!(
        SessionProof::new(&full, &disabled, at(T0)),
        Err(SessionProofError::Ended)
    );
    assert_eq!(
        PasswordChangeProof::new(&must_change, &disabled, at(T0)),
        Err(SessionProofError::Ended)
    );
    assert_eq!(
        AccessReviewProof::new(&review, &disabled, at(T0)),
        Err(SessionProofError::Ended)
    );
    close(database, db).await;
}
