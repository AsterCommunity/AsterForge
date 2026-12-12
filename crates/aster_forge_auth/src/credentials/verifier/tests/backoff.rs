//! Backoff of rejections, infrastructure failures, rehashing and queued bursts.

use super::*;

#[tokio::test]
async fn rejections_back_off_and_backed_off_attempts_do_no_work_and_are_not_recorded() {
    let fixture = fixture(3, 1).await;
    // Unknown identifiers back off exactly like known ones.
    for identifier in ["alice", "nobody"] {
        for _ in 0..3 {
            assert!(rejected(&fixture.verify(identifier, "wrong").await).is_some());
        }
        let lookups = fixture.lookups();
        let scenario = Scenario::new();
        let acquired = scenario.arm(PERMIT_ACQUIRED).unwrap();
        let holder = hold(&scenario, &fixture.verifier.hasher);
        let held = acquired.reached().await.unwrap();
        assert_full(&fixture.verifier.hasher).await;
        for _ in 0..3 {
            // Even the right password: nothing is looked up or hashed (the
            // budget is held), and the deadline is not extended.
            assert!(matches!(
                fixture.verify(identifier, "right horse").await,
                CredentialOutcome::Backoff {
                    retry_after_seconds: 2
                }
            ));
        }
        held.release();
        let _ = holder.join().await;
        assert_eq!(fixture.lookups(), lookups);
    }
    // Other sources and identifiers are unaffected.
    assert!(matches!(
        fixture
            .verify_from("alice", "right horse", "198.51.100.8")
            .await,
        CredentialOutcome::Accepted(_)
    ));
}

/// The bucket is the canonical key: case and whitespace variants of one
/// username share it, and a success resets it.
#[tokio::test]
async fn the_backoff_bucket_is_the_canonical_identifier() {
    let fixture = fixture(3, 2).await;
    for spelling in ["alice", " Alice", "ALICE "] {
        assert_eq!(parsed(spelling), parsed("alice"));
        assert!(rejected(&fixture.verify(spelling, "wrong").await).is_some());
    }
    assert!(matches!(
        fixture.verify("alice", "right horse").await,
        CredentialOutcome::Backoff { .. }
    ));
    // A success elsewhere does not clear it; the bucket is per source.
    assert!(matches!(
        fixture
            .verify_from("Alice", "right horse", "198.51.100.9")
            .await,
        CredentialOutcome::Accepted(_)
    ));
    assert!(matches!(
        fixture.verify("alice", "right horse").await,
        CredentialOutcome::Backoff { .. }
    ));
}

#[tokio::test]
async fn an_acceptance_resets_the_failures_before_the_threshold() {
    let fixture = fixture(3, 2).await;
    for _ in 0..2 {
        assert!(rejected(&fixture.verify("alice", "wrong").await).is_some());
    }
    assert!(matches!(
        fixture.verify("alice", "right horse").await,
        CredentialOutcome::Accepted(_)
    ));
    for _ in 0..2 {
        assert!(rejected(&fixture.verify("alice", "wrong").await).is_some());
    }
    assert!(matches!(
        fixture.verify("alice", "right horse").await,
        CredentialOutcome::Accepted(_)
    ));
}

/// N concurrent wrong passwords are N failures: one below the threshold
/// stays open, at the threshold the bucket backs off.
#[tokio::test]
async fn concurrent_failures_are_counted_exactly() {
    for (failures, backs_off) in [(4_usize, false), (5, true)] {
        let fixture = Arc::new(fixture(5, 8).await);
        let barrier = Arc::new(tokio::sync::Barrier::new(failures));
        let attempts: Vec<_> = (0..failures)
            .map(|_| {
                let (fixture, barrier) = (Arc::clone(&fixture), Arc::clone(&barrier));
                tokio::spawn(async move {
                    barrier.wait().await;
                    rejected(&fixture.verify("alice", "wrong").await)
                })
            })
            .collect();
        for outcome in join_all(attempts).await {
            assert_eq!(outcome, Some(CredentialRejectionReason::WrongPassword));
        }
        assert_eq!(
            matches!(
                fixture.verify("alice", "right horse").await,
                CredentialOutcome::Backoff { .. }
            ),
            backs_off,
            "{failures}"
        );
    }
}

/// Awaits already-spawned tasks in order.
async fn join_all<T: Send + 'static>(handles: Vec<tokio::task::JoinHandle<T>>) -> Vec<T> {
    let mut results = Vec::new();
    for handle in handles {
        results.push(handle.await.unwrap());
    }
    results
}

#[tokio::test]
async fn infrastructure_failures_record_nothing() {
    let fixture = fixture(1, 2).await;
    let attempt = CredentialAttempt {
        identifier: "alice",
        password: "wrong",
        source: client(SOURCE),
    };
    let failed = fixture
        .verifier
        .verify(attempt, |_: &LoginIdentifier| async {
            Err::<Option<Account>, _>("lookup down")
        })
        .await;
    assert!(matches!(
        failed,
        Err(CredentialError::Lookup("lookup down"))
    ));
    // Fixed text: the lookup's (driver's) message never reaches `Display`.
    let error = failed.unwrap_err();
    assert_eq!(error.to_string(), "credential lookup failed");
    assert!(!format!("{error}").contains("lookup down"));
    // Threshold 1: a single recorded failure would back off now.
    assert!(matches!(
        fixture.verify("alice", "right horse").await,
        CredentialOutcome::Accepted(_)
    ));
}

#[tokio::test]
async fn outdated_hashes_ask_for_a_rehash_after_acceptance() {
    let cache: Arc<dyn CacheBackend> = Arc::new(MemoryCache::new(
        60,
        aster_forge_cache::CacheMetrics::disabled(),
    ));
    let verifier = CredentialVerifier::new(
        PasswordHashRuntime::with_policy(PasswordHashConcurrency::new::<1>(), policy(16)),
        LoginBackoff::new(
            cache,
            limiter(fixed(NOW)).await,
            aster_forge_utils::reverse_dns::ReverseDns::new("com.example.test.login"),
            crate::credentials::LoginBackoffPolicy::new(
                crate::credentials::DEFAULT_LOGIN_BACKOFF_THRESHOLD,
                crate::credentials::DEFAULT_LOGIN_BACKOFF_WINDOW,
                crate::credentials::DEFAULT_LOGIN_BACKOFF_INITIAL_DELAY,
                crate::credentials::DEFAULT_LOGIN_BACKOFF_MAX_DELAY,
                crate::credentials::AttemptBucket {
                    limit: aster_forge_cache::GcraLimitConfig::new(
                        std::num::NonZeroU64::MIN,
                        std::num::NonZeroU32::new(1000).unwrap(),
                    )
                    .unwrap(),
                    fallback: aster_forge_cache::GcraFallback::Local,
                },
            )
            .unwrap(),
            Arc::new(fixed(NOW)),
        ),
        UsernamePolicy::ASCII_4_TO_16,
    )
    .await
    .unwrap();
    let old = Account {
        id: 1,
        login: "alice".into(),
        disabled: false,
        hash: Some(hash_password("pw", &policy(8)).unwrap()),
    };
    let outcome = verifier
        .verify(
            CredentialAttempt {
                identifier: "alice",
                password: "pw",
                source: client(SOURCE),
            },
            |_: &LoginIdentifier| {
                let old = old.clone();
                async move { Ok::<_, Infallible>(Some(old)) }
            },
        )
        .await
        .unwrap();
    let CredentialOutcome::Accepted(accepted) = outcome else {
        panic!("{outcome:?}");
    };
    let (_, hashes) = admit_counting(&verifier, accepted).await;
    assert_eq!(hashes, 1, "the outdated hash is replaced");
}

#[tokio::test]
async fn a_disabled_backoff_still_verifies_and_debug_hides_the_attempt() {
    let verifier = CredentialVerifier::new(
        PasswordHashRuntime::with_policy(PasswordHashConcurrency::new::<1>(), policy(8)),
        LoginBackoff::disabled(),
        UsernamePolicy::ASCII_4_TO_16,
    )
    .await
    .unwrap();
    assert!(!verifier.backoff().is_enabled());
    let attempt = CredentialAttempt {
        identifier: "alice@example.com",
        password: "hunter2",
        source: client(SOURCE),
    };
    let debug = format!("{attempt:?} {verifier:?}");
    assert!(!debug.contains("alice") && !debug.contains("hunter2") && !debug.contains("argon2"));
    for _ in 0..5 {
        let outcome = verifier
            .verify(attempt, |_: &LoginIdentifier| async {
                Ok::<Option<Account>, Infallible>(None)
            })
            .await
            .unwrap();
        assert_eq!(
            rejected(&outcome),
            Some(CredentialRejectionReason::UnknownAccount)
        );
    }
}

/// A burst passes the first check together; an attempt still queued for the
/// hash when the bucket enters backoff gets `Backoff` (even with the right
/// password, and for an unknown identifier after its dummy hash) and is not
/// recorded. The first check is observed through the cache read, and the
/// hash budget is held until the backoff exists.
#[tokio::test]
async fn a_queued_attempt_of_a_burst_never_learns_its_result_after_the_bucket_backs_off() {
    for (identifier, password) in [("alice", "right horse"), ("nobody", "whatever")] {
        let (reads, mut read) = tokio::sync::mpsc::unbounded_channel();
        let cache: Arc<dyn CacheBackend> = Arc::new(SignallingCache {
            inner: MemoryCache::new(3_600, aster_forge_cache::CacheMetrics::disabled()),
            reads,
        });
        let backoff = LoginBackoff::new(
            cache,
            limiter(fixed(NOW)).await,
            aster_forge_utils::reverse_dns::ReverseDns::new("com.example.test.login"),
            LoginBackoffPolicy::new(
                crate::credentials::BackoffThreshold::new::<3>(),
                crate::credentials::BackoffSeconds::secs::<900>(),
                crate::credentials::BackoffSeconds::secs::<2>(),
                crate::credentials::BackoffSeconds::secs::<60>(),
                roomy_bucket(),
            )
            .unwrap(),
            Arc::new(fixed(NOW)),
        );
        let hasher =
            PasswordHashRuntime::with_policy(PasswordHashConcurrency::new::<1>(), policy(8));
        let mut fixture = fixture(3, 1).await;
        fixture.verifier = CredentialVerifier::new(hasher, backoff, UsernamePolicy::ASCII_4_TO_16)
            .await
            .unwrap();
        let fixture = Arc::new(fixture);
        let scenario = Scenario::new();
        let acquired = scenario.arm(PERMIT_ACQUIRED).unwrap();
        let holder = hold(&scenario, &fixture.verifier.hasher);
        let held = acquired.reached().await.unwrap();
        assert_full(&fixture.verifier.hasher).await;

        let queued = tokio::spawn({
            let fixture = Arc::clone(&fixture);
            async move { fixture.verify(identifier, password).await }
        });
        read.recv().await.unwrap(); // the first check read: Allowed
        let key = LoginBackoffKey::new(&parsed(identifier), client(SOURCE));
        for _ in 0..3 {
            let _ = fixture.verifier.backoff().record_failure(&key).await;
        }
        held.release();
        let _ = holder.join().await;
        assert!(
            matches!(
                queued.await.unwrap(),
                CredentialOutcome::Backoff {
                    retry_after_seconds: 2
                }
            ),
            "{identifier}"
        );
        // Not recorded: a fourth failure would have doubled the delay to 4.
        let _ = fixture.verifier.backoff().record_failure(&key).await;
        assert_eq!(
            fixture.verifier.backoff().check(&key).await,
            LoginBackoffDecision::Backoff {
                retry_after_seconds: 4
            },
            "{identifier}"
        );
    }
}

/// The dummy hash an unknown account is checked against costs what a real
/// account's hash costs: it is made with the runtime's own policy, never a
/// cheaper fixed one.
#[tokio::test]
async fn the_dummy_hash_follows_the_runtime_policy() {
    for memory_kib in [8, 16] {
        let verifier = CredentialVerifier::new(
            PasswordHashRuntime::with_policy(
                PasswordHashConcurrency::new::<1>(),
                policy(memory_kib),
            ),
            LoginBackoff::disabled(),
            UsernamePolicy::ASCII_4_TO_16,
        )
        .await
        .unwrap();
        let params = format!("$m={memory_kib},");
        assert!(
            verifier.dummy_hash.contains(&params),
            "{memory_kib} KiB: {}",
            verifier.dummy_hash
        );
    }
}
