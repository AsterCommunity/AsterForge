//! Unusable, foreign and legacy stored hashes, and the backoff deadline.

use super::*;

/// An unusable stored hash (corrupt, empty, a legacy format) is a budgeted
/// rejection that costs a hash, never a fast error that would reveal the
/// account.
#[tokio::test]
async fn an_unusable_stored_hash_is_a_counted_rejection() {
    let fixture = fixture(2, 2).await;
    for stored in ["not a phc string", "", "$2b$12$legacybcrypthashvalue"] {
        let account = Account {
            id: 9,
            login: "alice".into(),
            disabled: false,
            hash: Some(stored.into()),
        };
        let outcome = fixture
            .verifier
            .verify(
                CredentialAttempt {
                    identifier: "alice",
                    password: "anything",
                    source: SOURCE.parse().unwrap(),
                },
                |_: &LoginIdentifier| {
                    let account = account.clone();
                    async move { Ok::<_, Infallible>(Some(account)) }
                },
            )
            .await
            .unwrap();
        if stored == "$2b$12$legacybcrypthashvalue" {
            // Threshold 2: the first two rejections counted.
            assert!(
                matches!(outcome, CredentialOutcome::Backoff { .. }),
                "{outcome:?}"
            );
        } else {
            assert_eq!(
                rejected(&outcome),
                Some(CredentialRejectionReason::UnusableStoredHash),
                "{stored:?}"
            );
        }
    }
}

/// An account found by a lookup whose comparison is looser than bytes (an
/// accent- or case-insensitive collation) is not the identifier's account:
/// it verifies like an unknown one, under the identifier's own bucket.
#[tokio::test]
async fn an_account_stored_under_another_spelling_is_unknown() {
    let fixture = fixture(16, 2).await;
    let hash = hash_password("right horse", &policy(8)).unwrap();
    for stored in ["álice", "alice\u{200b}", "Alice"] {
        let account = Account {
            id: 1,
            login: stored.into(),
            disabled: false,
            hash: Some(hash.clone()),
        };
        let outcome = fixture
            .verifier
            .verify(
                CredentialAttempt {
                    identifier: "alice",
                    password: "right horse",
                    source: SOURCE.parse().unwrap(),
                },
                |_: &LoginIdentifier| {
                    let account = account.clone();
                    async move { Ok::<_, Infallible>(Some(account)) }
                },
            )
            .await
            .unwrap();
        assert_eq!(
            rejected(&outcome),
            Some(CredentialRejectionReason::UnknownAccount),
            "{stored:?}"
        );
    }
}

/// Verifies `password` for `alice` stored with `hash` and returns the outcome
/// and how many hash permits it took.
async fn verify_stored(
    verifier: &CredentialVerifier<UsernamePolicy>,
    hash: &str,
    password: &str,
) -> (CredentialOutcome<Account, LoginIdentifier>, usize) {
    let account = Account {
        id: 9,
        login: "alice".into(),
        disabled: false,
        hash: Some(hash.into()),
    };
    let (outcome, permits) = permits(
        &verifier.hasher,
        verifier.verify(
            CredentialAttempt {
                identifier: "alice",
                password,
                source: SOURCE.parse().unwrap(),
            },
            |_: &LoginIdentifier| async move { Ok::<_, Infallible>(Some(account)) },
        ),
    )
    .await;
    (outcome.unwrap(), permits)
}

/// Review finding D5: an unusable stored hash must queue for the hash budget
/// exactly once, with the dummy verified on the same permit. Queuing twice
/// (once for the stored hash, once for the dummy) lets a tight budget tell
/// such an account apart from an unknown one. Covers the legacy and broken
/// stored values products can hold.
#[tokio::test]
async fn an_unusable_stored_hash_takes_exactly_one_permit() {
    let fixture = fixture(16, 1).await;
    let over_limit = hash_password(
        "right horse",
        &PasswordHashPolicy::new(
            PasswordHashWorkFactor::new(128, 1, 1, 32).unwrap(),
            PasswordHashVerificationLimits::new(128, 1, 1, 32).unwrap(),
        )
        .unwrap(),
    )
    .unwrap();
    let overlong = format!(
        "$argon2id$v=19$m=8,t=1,p=1${}${}",
        "A".repeat(22),
        "B".repeat(100_000)
    );
    for (name, stored) in [
        ("empty PHC", String::new()),
        ("not a PHC string", "not a phc string".to_string()),
        (
            "bcrypt",
            "$2b$12$GhvMmNVjRW29ulnudl.LbuAnUtN/LRfe1JsBm1Xu6LE3059z5Tr8m".to_string(),
        ),
        ("overlong PHC", overlong),
        ("Argon2 over the verification limits", over_limit),
    ] {
        // Even the right password: the stored value cannot vouch for it.
        let (outcome, permits) = verify_stored(&fixture.verifier, &stored, "right horse").await;
        assert_eq!(
            rejected(&outcome),
            Some(CredentialRejectionReason::UnusableStoredHash),
            "{name}"
        );
        assert_eq!(permits, 1, "{name}");
    }
    // The same single permit as an unknown account and a wrong password.
    for (identifier, password) in [("nobody", "right horse"), ("alice", "wrong")] {
        let (outcome, permits) = permits(
            &fixture.verifier.hasher,
            fixture.verify(identifier, password),
        )
        .await;
        assert!(rejected(&outcome).is_some());
        assert_eq!(permits, 1, "{identifier}");
    }
}

/// Accepted residual risk, pinned: a stored hash with older Argon2 parameters
/// is verified with its own parameters (one permit, no extra dummy), so its
/// cost differs from the dummy's current-policy cost. A wrong password is a
/// plain `WrongPassword` and the right one is accepted with `needs_rehash`;
/// rehashing on login is what closes the gap over time. If this test needs to
/// change, the timing trade-off in the module documentation changes with it.
#[tokio::test]
async fn legacy_parameter_hashes_cost_their_own_parameters_an_accepted_residual_risk() {
    let verifier = CredentialVerifier::new(
        PasswordHashRuntime::with_policy(PasswordHashConcurrency::new::<1>(), policy(16)),
        LoginBackoff::disabled(),
        UsernamePolicy::ASCII_4_TO_16,
    )
    .await
    .unwrap();
    assert!(verifier.dummy_hash.contains("$m=16,"));
    let legacy = hash_password("right horse", &policy(8)).unwrap();
    assert!(legacy.contains("$m=8,"));

    let (outcome, permits) = verify_stored(&verifier, &legacy, "wrong").await;
    assert_eq!(
        rejected(&outcome),
        Some(CredentialRejectionReason::WrongPassword)
    );
    assert_eq!(permits, 1, "the legacy hash alone, no second dummy hash");

    let (outcome, permits) = verify_stored(&verifier, &legacy, "right horse").await;
    let CredentialOutcome::Accepted(accepted) = outcome else {
        panic!("{outcome:?}");
    };
    assert!(accepted.needs_rehash());
    assert_eq!(permits, 1);
}

/// At the threshold the bucket backs off; an attempt exactly at the deadline
/// is admitted, and its success clears the bucket completely: the count starts
/// over, so the next run of failures backs off at the initial delay again.
#[tokio::test]
async fn a_success_exactly_at_the_backoff_deadline_clears_the_bucket() {
    let clock = fixed(NOW);
    let cache: Arc<dyn CacheBackend> = Arc::new(MemoryCache::new(
        3_600,
        aster_forge_cache::CacheMetrics::disabled(),
    ));
    let verifier = CredentialVerifier::new(
        PasswordHashRuntime::with_policy(PasswordHashConcurrency::new::<2>(), policy(8)),
        LoginBackoff::new(
            cache,
            aster_forge_cache::GcraLimiter::new(
                std::sync::Arc::new(aster_forge_cache::MemoryCache::new(
                    60,
                    aster_forge_cache::CacheMetrics::disabled(),
                )),
                aster_forge_cache::RedisEvictionPolicy::RequireNoEviction,
                std::sync::Arc::new(aster_forge_utils::time::SystemClock),
            )
            .await
            .unwrap(),
            aster_forge_utils::reverse_dns::ReverseDns::new("com.example.test.login"),
            LoginBackoffPolicy::new(
                crate::credentials::BackoffThreshold::new::<3>(),
                crate::credentials::BackoffSeconds::secs::<900>(),
                crate::credentials::BackoffSeconds::secs::<2>(),
                crate::credentials::BackoffSeconds::secs::<60>(),
                roomy_bucket(),
            )
            .unwrap(),
            Arc::new(clock.clone()),
        ),
        UsernamePolicy::ASCII_4_TO_16,
    )
    .await
    .unwrap();
    let hash = hash_password("right horse", &policy(8)).unwrap();
    let alice = Account {
        id: 1,
        login: "alice".into(),
        disabled: false,
        hash: Some(hash),
    };
    let verify = |password: &'static str| {
        let (verifier, alice) = (verifier.clone(), alice.clone());
        async move {
            verifier
                .verify(
                    CredentialAttempt {
                        identifier: "alice",
                        password,
                        source: SOURCE.parse().unwrap(),
                    },
                    |_: &LoginIdentifier| async move { Ok::<_, Infallible>(Some(alice)) },
                )
                .await
                .unwrap()
        }
    };
    let key = LoginBackoffKey::new(&parsed("alice"), SOURCE.parse().unwrap());
    let failures_until_backoff = || async {
        for attempt in 1..=3 {
            assert_eq!(
                rejected(&verify("wrong").await),
                Some(CredentialRejectionReason::WrongPassword),
                "attempt {attempt}"
            );
        }
        // The initial delay: exactly three failures are counted.
        assert_eq!(
            verifier.backoff().check(&key).await,
            LoginBackoffDecision::Backoff {
                retry_after_seconds: 2
            }
        );
    };

    failures_until_backoff().await;
    clock.set(at(NOW + 1));
    assert!(matches!(
        verify("right horse").await,
        CredentialOutcome::Backoff {
            retry_after_seconds: 1
        }
    ));
    clock.set(at(NOW + 2));
    assert!(matches!(
        verify("right horse").await,
        CredentialOutcome::Accepted(_)
    ));
    assert_eq!(
        verifier.backoff().check(&key).await,
        LoginBackoffDecision::Allowed
    );
    // Uncleared, the old three failures would make these six and the delay 16.
    failures_until_backoff().await;
}

/// An unparsable or oversized identifier has no bucket: no backoff read, no
/// lookup, no hash and no recorded failure (every backoff read and record
/// goes through the signalling cache, which stays silent).
#[tokio::test]
async fn an_unparsable_identifier_touches_no_bucket() {
    let (reads, mut read) = tokio::sync::mpsc::unbounded_channel();
    let cache: Arc<dyn CacheBackend> = Arc::new(SignallingCache {
        inner: MemoryCache::new(3_600, aster_forge_cache::CacheMetrics::disabled()),
        reads,
    });
    let mut fixture = fixture(1, 1).await;
    fixture.verifier = CredentialVerifier::new(
        PasswordHashRuntime::with_policy(PasswordHashConcurrency::new::<1>(), policy(8)),
        LoginBackoff::new(
            cache,
            aster_forge_cache::GcraLimiter::new(
                std::sync::Arc::new(aster_forge_cache::MemoryCache::new(
                    60,
                    aster_forge_cache::CacheMetrics::disabled(),
                )),
                aster_forge_cache::RedisEvictionPolicy::RequireNoEviction,
                std::sync::Arc::new(aster_forge_utils::time::SystemClock),
            )
            .await
            .unwrap(),
            aster_forge_utils::reverse_dns::ReverseDns::new("com.example.test.login"),
            LoginBackoffPolicy::new(
                crate::credentials::BackoffThreshold::new::<1>(),
                crate::credentials::BackoffSeconds::secs::<900>(),
                crate::credentials::BackoffSeconds::secs::<2>(),
                crate::credentials::BackoffSeconds::secs::<60>(),
                roomy_bucket(),
            )
            .unwrap(),
            Arc::new(fixed(NOW)),
        ),
        UsernamePolicy::ASCII_4_TO_16,
    )
    .await
    .unwrap();
    let long = "a".repeat(DEFAULT_MAX_IDENTIFIER_BYTES.get::<usize>() + 1);
    for (identifier, reason) in [
        ("bad!name", CredentialRejectionReason::MalformedIdentifier),
        ("abc", CredentialRejectionReason::MalformedIdentifier),
        (
            "not-an-email@",
            CredentialRejectionReason::MalformedIdentifier,
        ),
        ("", CredentialRejectionReason::InvalidInput),
        (long.as_str(), CredentialRejectionReason::InvalidInput),
    ] {
        for _ in 0..3 {
            let (outcome, permits) = permits(
                &fixture.verifier.hasher,
                fixture.verify(identifier, "right horse"),
            )
            .await;
            assert_eq!(rejected(&outcome), Some(reason), "{identifier:?}");
            assert_eq!(permits, 0, "{identifier:?}: no hash");
        }
    }
    assert!(read.try_recv().is_err(), "no backoff read or record");
    assert_eq!(fixture.lookups(), 0);
}
