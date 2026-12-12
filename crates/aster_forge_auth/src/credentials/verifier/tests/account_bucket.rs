//! The identifier's attempt bucket, shared by every source (#733).

#![expect(
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use std::num::NonZeroUsize;

use aster_forge_logging::test_support::CapturedLogs;
use chrono::TimeDelta;

use super::*;

/// Two attempts at once, then one every 10 seconds.
fn two_per_ten_seconds() -> AttemptBucket {
    AttemptBucket {
        limit: GcraLimitConfig::new(NonZeroU64::new(10).unwrap(), NonZeroU32::new(2).unwrap())
            .unwrap(),
        fallback: GcraFallback::Local,
    }
}

/// The seconds a [`CredentialOutcome::Backoff`] asks the client to wait, or `None`.
fn retry_after(outcome: &CredentialOutcome<Account, LoginIdentifier>) -> Option<u64> {
    match outcome {
        CredentialOutcome::Backoff {
            retry_after_seconds,
        } => Some(*retry_after_seconds),
        _ => None,
    }
}

/// Every source and every spelling of one identifier takes from one bucket; an empty bucket
/// refuses even the right password before any lookup or hash, and refills at its rate.
#[tokio::test]
async fn every_source_takes_from_the_identifiers_one_bucket() {
    let clock = fixed(NOW);
    let fixture = fixture_with(16, 1, limiter(clock.clone()).await, two_per_ten_seconds()).await;
    let wrong = Some(CredentialRejectionReason::WrongPassword);
    assert_eq!(
        rejected(&fixture.verify_from("alice", "wrong", "198.51.100.1").await),
        wrong
    );
    assert_eq!(
        rejected(&fixture.verify_from(" ALICE ", "wrong", "2001:db8::1").await),
        wrong
    );

    let lookups = fixture.lookups();
    let (outcome, taken) = permits(
        &fixture.verifier.hasher,
        fixture.verify_from("alice", "right horse", "203.0.113.9"),
    )
    .await;
    assert_eq!(retry_after(&outcome), Some(10));
    assert_eq!((fixture.lookups(), taken), (lookups, 0));

    // Another identifier, known or not, has its own bucket.
    assert_eq!(
        rejected(&fixture.verify_from("nobody", "wrong", "203.0.113.9").await),
        Some(CredentialRejectionReason::UnknownAccount)
    );

    // A partial refill rounds up to whole seconds; a full interval admits one attempt.
    clock.advance(TimeDelta::milliseconds(3_500));
    let outcome = fixture.verify("alice", "right horse").await;
    assert_eq!(retry_after(&outcome), Some(7));
    clock.advance(TimeDelta::milliseconds(6_500));
    assert!(matches!(
        fixture.verify("alice", "right horse").await,
        CredentialOutcome::Accepted(_)
    ));
    let outcome = fixture.verify("alice", "right horse").await;
    assert_eq!(retry_after(&outcome), Some(10));
}

/// The source's backoff is checked first: attempts it refuses take nothing from the bucket, so
/// one source in backoff cannot drain the identifier's bucket for every other source.
#[tokio::test]
async fn a_backed_off_attempt_takes_nothing_from_the_bucket() {
    let fixture = fixture_with(1, 1, limiter(fixed(NOW)).await, two_per_ten_seconds()).await;
    let wrong = Some(CredentialRejectionReason::WrongPassword);
    assert_eq!(rejected(&fixture.verify("alice", "wrong").await), wrong);
    for _ in 0..3 {
        // The source's 2-second backoff, not the bucket's 10 seconds.
        let outcome = fixture.verify("alice", "wrong").await;
        assert_eq!(retry_after(&outcome), Some(2));
    }
    assert_eq!(
        rejected(&fixture.verify_from("alice", "wrong", "203.0.113.9").await),
        wrong
    );
    // The DEBUG event names which limit answered.
    let logs = CapturedLogs::new();
    let (source, bucket) = logs
        .capture_future(async {
            (
                fixture.verify("alice", "wrong").await,
                fixture.verify_from("alice", "wrong", "192.0.2.1").await,
            )
        })
        .await;
    assert_eq!(retry_after(&source), Some(2));
    assert_eq!(retry_after(&bucket), Some(10));
    let causes: Vec<_> = logs
        .events()
        .iter()
        .filter(|event| event.message == "credential verified")
        .map(|event| event.field("cause").map(str::to_owned))
        .collect();
    assert_eq!(
        causes,
        [
            Some("source_backoff".to_owned()),
            Some("attempt_bucket".to_owned())
        ]
    );
}

/// An empty or oversized password takes from the bucket too: it is an attempt like any other,
/// and the bucket is taken before the password is looked at.
#[tokio::test]
async fn a_password_the_verifier_refuses_unhashed_takes_from_the_bucket() {
    let fixture = fixture_with(16, 1, limiter(fixed(NOW)).await, two_per_ten_seconds()).await;
    let invalid = Some(CredentialRejectionReason::InvalidInput);
    let oversized = "x".repeat(DEFAULT_MAX_PASSWORD_BYTES.get::<usize>() + 1);
    assert_eq!(
        rejected(&fixture.verify_from("alice", "", "198.51.100.1").await),
        invalid
    );
    assert_eq!(
        rejected(
            &fixture
                .verify_from("alice", &oversized, "198.51.100.2")
                .await
        ),
        invalid
    );
    let outcome = fixture
        .verify_from("alice", "right horse", "198.51.100.3")
        .await;
    assert_eq!(retry_after(&outcome), Some(10));
}

/// A bucket that gives no decision refuses for one refill interval, before any lookup: a full
/// bucket map, or a clock GCRA cannot represent.
#[tokio::test]
async fn a_bucket_without_a_decision_refuses_for_one_refill_interval() {
    let full = MemoryCache::new(60, aster_forge_cache::CacheMetrics::disabled())
        .with_gcra_capacity(NonZeroUsize::MIN);
    let limiter_on_full = GcraLimiter::new(
        Arc::new(full),
        RedisEvictionPolicy::RequireNoEviction,
        Arc::new(fixed(NOW)),
    )
    .await
    .unwrap();
    let fixture = fixture_with(16, 1, limiter_on_full, two_per_ten_seconds()).await;
    assert_eq!(
        rejected(&fixture.verify("alice", "wrong").await),
        Some(CredentialRejectionReason::WrongPassword)
    );
    let lookups = fixture.lookups();
    let outcome = fixture.verify("dora", "right horse").await;
    assert_eq!(retry_after(&outcome), Some(10));
    assert_eq!(fixture.lookups(), lookups);

    // About the year 2128, past the latest time GCRA represents.
    let fixture = fixture_with(
        16,
        1,
        limiter(fixed(5_000_000_000)).await,
        two_per_ten_seconds(),
    )
    .await;
    let outcome = fixture.verify("alice", "right horse").await;
    assert_eq!(retry_after(&outcome), Some(10));
    assert_eq!(fixture.lookups(), 0);
}

/// A disabled backoff takes from no bucket.
#[tokio::test]
async fn a_disabled_backoff_has_no_bucket() {
    let hasher = PasswordHashRuntime::with_policy(PasswordHashConcurrency::new::<1>(), policy(8));
    let verifier = CredentialVerifier::new(
        hasher,
        LoginBackoff::disabled(),
        UsernamePolicy::ASCII_4_TO_16,
    )
    .await
    .unwrap();
    for _ in 0..10 {
        let outcome = verifier
            .verify(
                CredentialAttempt {
                    identifier: "alice",
                    password: "wrong",
                    source: client(SOURCE),
                },
                |_: &LoginIdentifier| async { Ok::<Option<Account>, Infallible>(None) },
            )
            .await
            .unwrap();
        assert!(rejected(&outcome).is_some(), "{outcome:?}");
    }
}
