use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use aster_forge_cache::{CacheBackend, MemoryCache};
use aster_forge_crypto::{
    PasswordHashPolicy, PasswordHashVerificationLimits, PasswordHashWorkFactor,
    hash_password_with_policy,
};

use super::*;
use crate::{FixedClock, LoginBackoffPolicy};

const NOW: i64 = 1_800_000_000;
const SOURCE: &str = "198.51.100.7";

fn policy(memory_kib: u32) -> PasswordHashPolicy {
    PasswordHashPolicy::new(
        PasswordHashWorkFactor::new(memory_kib, 1, 1, 32).unwrap(),
        PasswordHashVerificationLimits::new(64, 1, 1, 32).unwrap(),
    )
    .unwrap()
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Account {
    id: u32,
    login: String,
    disabled: bool,
    hash: Option<String>,
}

impl CredentialAccount for Account {
    fn login_key(&self) -> &str {
        &self.login
    }

    fn password_hash(&self) -> Option<&str> {
        self.hash.as_deref()
    }
}

struct Fixture {
    verifier: CredentialVerifier<FixedClock>,
    accounts: Vec<(&'static str, Account)>,
    lookups: Arc<AtomicUsize>,
}

async fn fixture(threshold: u32, concurrency: usize) -> Fixture {
    let cache: Arc<dyn CacheBackend> = Arc::new(MemoryCache::new(
        3_600,
        aster_forge_cache::CacheMetrics::disabled(),
    ));
    let backoff = LoginBackoff::with_clock(
        cache,
        "test:login",
        LoginBackoffPolicy::new(threshold, 900, 2, 60).unwrap(),
        FixedClock::new(NOW),
    );
    let hasher = PasswordHashRuntime::with_policy(concurrency, policy(8)).unwrap();
    let hash = hash_password_with_policy("right horse", &policy(8)).unwrap();
    Fixture {
        verifier: CredentialVerifier::new(hasher, backoff, UsernamePolicy::ASCII_4_TO_16)
            .await
            .unwrap(),
        accounts: vec![
            (
                "alice",
                Account {
                    id: 1,
                    login: "alice".into(),
                    disabled: false,
                    hash: Some(hash.clone()),
                },
            ),
            (
                "dora",
                Account {
                    id: 2,
                    login: "dora".into(),
                    disabled: true,
                    hash: Some(hash),
                },
            ),
            (
                "extern",
                Account {
                    id: 3,
                    login: "extern".into(),
                    disabled: false,
                    hash: None,
                },
            ),
        ],
        lookups: Arc::new(AtomicUsize::new(0)),
    }
}

fn parsed(identifier: &str) -> LoginIdentifier {
    LoginIdentifier::parse(identifier, &UsernamePolicy::ASCII_4_TO_16).unwrap()
}

impl Fixture {
    async fn verify(&self, identifier: &str, password: &str) -> CredentialOutcome<Account> {
        self.verify_from(identifier, password, SOURCE).await
    }

    async fn verify_from(
        &self,
        identifier: &str,
        password: &str,
        source: &str,
    ) -> CredentialOutcome<Account> {
        let lookups = Arc::clone(&self.lookups);
        let accounts = self.accounts.clone();
        self.verifier
            .verify(
                CredentialAttempt {
                    identifier,
                    password,
                    source: source.parse().unwrap(),
                },
                |identifier: &LoginIdentifier| {
                    lookups.fetch_add(1, Ordering::SeqCst);
                    let found = accounts
                        .iter()
                        .find(|(name, _)| *name == identifier.canonical())
                        .map(|(_, account)| account.clone());
                    async move { Ok::<_, Infallible>(found) }
                },
            )
            .await
            .unwrap()
    }

    fn lookups(&self) -> usize {
        self.lookups.load(Ordering::SeqCst)
    }
}

fn rejected(outcome: &CredentialOutcome<Account>) -> Option<CredentialRejectionReason> {
    match outcome {
        CredentialOutcome::Rejected(rejection) => Some(rejection.reason()),
        _ => None,
    }
}

#[tokio::test]
async fn the_right_password_hands_back_the_account_whatever_its_state() {
    let fixture = fixture(3, 2).await;
    for (identifier, id) in [("alice", 1), (" ALICE ", 1), ("dora", 2)] {
        match fixture.verify(identifier, "right horse").await {
            CredentialOutcome::Accepted(verified) => {
                assert_eq!(verified.account().id, id);
                assert_eq!(
                    verified.identifier().canonical(),
                    identifier.trim().to_lowercase()
                );
                assert!(!verified.needs_rehash());
                // State is the product's to check, only now.
                assert_eq!(verified.into_account().disabled, id == 2);
            }
            other => panic!("{identifier}: {other:?}"),
        }
    }
}

/// Unknown identifiers, accounts without a local password, wrong passwords
/// (including on a disabled account), malformed identifiers and invalid
/// input are all the same opaque rejection; only the audit reason differs.
#[tokio::test]
async fn every_rejection_is_the_same_opaque_outcome() {
    let fixture = fixture(16, 2).await;
    let long_identifier = "a".repeat(DEFAULT_MAX_IDENTIFIER_BYTES + 1);
    let long_password = "p".repeat(DEFAULT_MAX_PASSWORD_BYTES + 1);
    for (identifier, password, reason) in [
        (
            "nobody",
            "right horse",
            CredentialRejectionReason::UnknownAccount,
        ),
        (
            "extern",
            "right horse",
            CredentialRejectionReason::NoLocalPassword,
        ),
        ("alice", "wrong", CredentialRejectionReason::WrongPassword),
        ("dora", "wrong", CredentialRejectionReason::WrongPassword),
        (
            "bad!name",
            "right horse",
            CredentialRejectionReason::MalformedIdentifier,
        ),
        (
            "   ",
            "right horse",
            CredentialRejectionReason::MalformedIdentifier,
        ),
        ("", "right horse", CredentialRejectionReason::InvalidInput),
        ("alice", "", CredentialRejectionReason::InvalidInput),
        (
            long_identifier.as_str(),
            "right horse",
            CredentialRejectionReason::InvalidInput,
        ),
        (
            "alice",
            long_password.as_str(),
            CredentialRejectionReason::InvalidInput,
        ),
    ] {
        let outcome = fixture.verify(identifier, password).await;
        assert_eq!(rejected(&outcome), Some(reason), "{identifier:?}");
        // The public shape carries nothing but the audit reason.
        assert_eq!(
            format!("{outcome:?}"),
            format!("Rejected(CredentialRejection {{ reason: {reason:?} }})")
        );
    }
    assert_eq!(fixture.lookups(), 4, "lookup only for well-formed input");
    assert_eq!(
        CredentialRejectionReason::WrongPassword.as_str(),
        "wrong_password"
    );
}

#[tokio::test]
async fn input_limits_are_inclusive() {
    let fixture = fixture(16, 2).await;
    let verifier = fixture
        .verifier
        .clone()
        .with_limits(CredentialLimits::new(5, 11).unwrap());
    let run = |identifier: &'static str, password: &'static str| {
        let verifier = verifier.clone();
        let accounts = fixture.accounts.clone();
        async move {
            verifier
                .verify(
                    CredentialAttempt {
                        identifier,
                        password,
                        source: SOURCE.parse().unwrap(),
                    },
                    |identifier: &LoginIdentifier| {
                        let found = accounts
                            .iter()
                            .find(|(name, _)| *name == identifier.canonical())
                            .map(|(_, account)| account.clone());
                        async move { Ok::<_, Infallible>(found) }
                    },
                )
                .await
                .unwrap()
        }
    };
    assert!(matches!(
        run("alice", "right horse").await,
        CredentialOutcome::Accepted(_)
    ));
    assert_eq!(
        rejected(&run("alice ", "right horse").await),
        Some(CredentialRejectionReason::InvalidInput),
        "6 > 5 identifier bytes"
    );
    assert_eq!(
        rejected(&run("alice", "right horse!").await),
        Some(CredentialRejectionReason::InvalidInput),
        "12 > 11 password bytes"
    );
    assert!(CredentialLimits::new(0, 1).is_err());
    assert!(CredentialLimits::new(1, 0).is_err());
    assert_eq!(CredentialLimits::default().max_password_bytes(), 1024);
}

/// Saturate the hash budget: every account-dependent path stays queued
/// behind it and then takes exactly one permit; invalid input and
/// unparsable identifiers (public rules, no account can match) answer at
/// once without one.
#[tokio::test]
async fn known_and_unknown_identifiers_both_queue_for_exactly_one_hash() {
    let fixture = fixture(16, 1).await;
    let budget = fixture.verifier.hasher.budget_for_tests();
    for (identifier, password, hashes) in [
        ("nobody", "right horse", true),
        ("extern", "right horse", true),
        ("alice", "wrong", true),
        ("alice", "right horse", true),
        ("dora", "wrong", true),
        ("bad!name", "right horse", false),
        ("alice", "", false),
        ("", "right horse", false),
    ] {
        let taken = fixture.verifier.hasher.permits_taken_for_tests();
        let permit = Arc::clone(&budget).acquire_owned().await.unwrap();
        let attempt = fixture.verify(identifier, password);
        tokio::pin!(attempt);
        let finished = tokio::time::timeout(Duration::from_millis(50), &mut attempt).await;
        assert_eq!(finished.is_err(), hashes, "{identifier:?} {password:?}");
        drop(permit);
        if hashes {
            let _ = attempt.await;
        }
        assert_eq!(
            fixture.verifier.hasher.permits_taken_for_tests() - taken,
            usize::from(hashes),
            "{identifier:?} {password:?}"
        );
    }
}

#[tokio::test]
async fn rejections_back_off_and_backed_off_attempts_do_no_work_and_are_not_recorded() {
    let fixture = fixture(3, 1).await;
    // Unknown identifiers back off exactly like known ones.
    for identifier in ["alice", "nobody"] {
        for _ in 0..3 {
            assert!(rejected(&fixture.verify(identifier, "wrong").await).is_some());
        }
        let lookups = fixture.lookups();
        let budget = fixture.verifier.hasher.budget_for_tests();
        let permit = Arc::clone(&budget).acquire_owned().await.unwrap();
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
        drop(permit);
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
        source: SOURCE.parse().unwrap(),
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
        PasswordHashRuntime::with_policy(1, policy(16)).unwrap(),
        LoginBackoff::with_clock(
            cache,
            "ns",
            LoginBackoffPolicy::default(),
            FixedClock::new(NOW),
        ),
        UsernamePolicy::ASCII_4_TO_16,
    )
    .await
    .unwrap();
    let old = Account {
        id: 1,
        login: "alice".into(),
        disabled: false,
        hash: Some(hash_password_with_policy("pw", &policy(8)).unwrap()),
    };
    let outcome = verifier
        .verify(
            CredentialAttempt {
                identifier: "alice",
                password: "pw",
                source: SOURCE.parse().unwrap(),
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
    assert!(accepted.needs_rehash());
}

#[tokio::test]
async fn a_disabled_backoff_still_verifies_and_debug_hides_the_attempt() {
    let verifier = CredentialVerifier::new(
        PasswordHashRuntime::with_policy(1, policy(8)).unwrap(),
        LoginBackoff::disabled(),
        UsernamePolicy::ASCII_4_TO_16,
    )
    .await
    .unwrap();
    assert!(!verifier.backoff().is_enabled());
    let attempt = CredentialAttempt {
        identifier: "alice@example.com",
        password: "hunter2",
        source: SOURCE.parse().unwrap(),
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

/// Forwards to a memory cache and reports each read, so a test knows an
/// attempt has passed its first backoff check (one deadline read) without
/// relying on scheduling.
struct SignallingCache {
    inner: MemoryCache,
    reads: tokio::sync::mpsc::UnboundedSender<()>,
}

#[async_trait::async_trait]
impl CacheBackend for SignallingCache {
    fn backend_name(&self) -> &'static str {
        "signalling"
    }
    async fn health_check(&self) -> aster_forge_cache::Result<()> {
        self.inner.health_check().await
    }
    async fn get_bytes(&self, key: &str) -> Option<Vec<u8>> {
        let value = self.inner.get_bytes(key).await;
        let _ = self.reads.send(());
        value
    }
    async fn take_bytes(&self, key: &str) -> Option<Vec<u8>> {
        self.inner.take_bytes(key).await
    }
    async fn set_bytes(&self, key: &str, value: Vec<u8>, ttl_secs: Option<u64>) {
        self.inner.set_bytes(key, value, ttl_secs).await;
    }
    async fn set_bytes_if_absent(&self, key: &str, value: Vec<u8>, ttl_secs: Option<u64>) -> bool {
        self.inner.set_bytes_if_absent(key, value, ttl_secs).await
    }
    async fn increment(&self, key: &str, delta: u64, ttl_secs: Option<u64>) -> Option<u64> {
        self.inner.increment(key, delta, ttl_secs).await
    }
    async fn check_gcra_support(
        &self,
        eviction: aster_forge_cache::RedisEvictionPolicy,
    ) -> Result<(), aster_forge_cache::GcraStartupError> {
        self.inner.check_gcra_support(eviction).await
    }

    async fn gcra_acquire(
        &self,
        ready: &aster_forge_cache::GcraReady,
        key: &str,
        limit: aster_forge_cache::GcraLimit,
        clock: &dyn aster_forge_cache::GcraClock,
        fallback: aster_forge_cache::GcraFallback,
    ) -> Result<aster_forge_cache::GcraOutcome, aster_forge_cache::GcraError> {
        self.inner
            .gcra_acquire(ready, key, limit, clock, fallback)
            .await
    }
    async fn delete(&self, key: &str) {
        self.inner.delete(key).await;
    }
    async fn invalidate_prefix(&self, prefix: &str) {
        self.inner.invalidate_prefix(prefix).await;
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
        let backoff = LoginBackoff::with_clock(
            cache,
            "test:login",
            LoginBackoffPolicy::new(3, 900, 2, 60).unwrap(),
            FixedClock::new(NOW),
        );
        let hasher = PasswordHashRuntime::with_policy(1, policy(8)).unwrap();
        let mut fixture = fixture(3, 1).await;
        fixture.verifier = CredentialVerifier::new(hasher, backoff, UsernamePolicy::ASCII_4_TO_16)
            .await
            .unwrap();
        let fixture = Arc::new(fixture);
        let budget = fixture.verifier.hasher.budget_for_tests();
        let permit = Arc::clone(&budget).acquire_owned().await.unwrap();

        let queued = tokio::spawn({
            let fixture = Arc::clone(&fixture);
            async move { fixture.verify(identifier, password).await }
        });
        read.recv().await.unwrap(); // the first check read: Allowed
        let key = LoginBackoffKey::new(&parsed(identifier), SOURCE.parse().unwrap());
        for _ in 0..3 {
            let _ = fixture.verifier.backoff().record_failure(&key).await;
        }
        drop(permit);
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
            PasswordHashRuntime::with_policy(1, policy(memory_kib)).unwrap(),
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
    let hash = hash_password_with_policy("right horse", &policy(8)).unwrap();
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
async fn verify_stored<C: Clock>(
    verifier: &CredentialVerifier<C>,
    hash: &str,
    password: &str,
) -> (CredentialOutcome<Account>, usize) {
    let account = Account {
        id: 9,
        login: "alice".into(),
        disabled: false,
        hash: Some(hash.into()),
    };
    let taken = verifier.hasher.permits_taken_for_tests();
    let outcome = verifier
        .verify(
            CredentialAttempt {
                identifier: "alice",
                password,
                source: SOURCE.parse().unwrap(),
            },
            |_: &LoginIdentifier| async move { Ok::<_, Infallible>(Some(account)) },
        )
        .await
        .unwrap();
    (outcome, verifier.hasher.permits_taken_for_tests() - taken)
}

/// Review finding D5: an unusable stored hash must queue for the hash budget
/// exactly once, with the dummy verified on the same permit. Queuing twice
/// (once for the stored hash, once for the dummy) lets a tight budget tell
/// such an account apart from an unknown one. Covers the legacy and broken
/// stored values products can hold.
#[tokio::test]
async fn an_unusable_stored_hash_takes_exactly_one_permit() {
    let fixture = fixture(16, 1).await;
    let over_limit = hash_password_with_policy(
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
        let taken = fixture.verifier.hasher.permits_taken_for_tests();
        assert!(rejected(&fixture.verify(identifier, password).await).is_some());
        assert_eq!(
            fixture.verifier.hasher.permits_taken_for_tests() - taken,
            1,
            "{identifier}"
        );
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
        PasswordHashRuntime::with_policy(1, policy(16)).unwrap(),
        LoginBackoff::disabled(),
        UsernamePolicy::ASCII_4_TO_16,
    )
    .await
    .unwrap();
    assert!(verifier.dummy_hash.contains("$m=16,"));
    let legacy = hash_password_with_policy("right horse", &policy(8)).unwrap();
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

/// A clock tests move by hand.
#[derive(Clone)]
struct SteppingClock(Arc<std::sync::atomic::AtomicI64>);

impl SteppingClock {
    fn set(&self, seconds: i64) {
        self.0.store(seconds, Ordering::SeqCst);
    }
}

impl Clock for SteppingClock {
    fn now_unix_seconds(&self) -> crate::Result<i64> {
        Ok(self.0.load(Ordering::SeqCst))
    }
}

/// At the threshold the bucket backs off; an attempt exactly at the deadline
/// is admitted, and its success clears the bucket completely: the count starts
/// over, so the next run of failures backs off at the initial delay again.
#[tokio::test]
async fn a_success_exactly_at_the_backoff_deadline_clears_the_bucket() {
    let clock = SteppingClock(Arc::new(std::sync::atomic::AtomicI64::new(NOW)));
    let cache: Arc<dyn CacheBackend> = Arc::new(MemoryCache::new(
        3_600,
        aster_forge_cache::CacheMetrics::disabled(),
    ));
    let verifier = CredentialVerifier::new(
        PasswordHashRuntime::with_policy(2, policy(8)).unwrap(),
        LoginBackoff::with_clock(
            cache,
            "test:login",
            LoginBackoffPolicy::new(3, 900, 2, 60).unwrap(),
            clock.clone(),
        ),
        UsernamePolicy::ASCII_4_TO_16,
    )
    .await
    .unwrap();
    let hash = hash_password_with_policy("right horse", &policy(8)).unwrap();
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
    clock.set(NOW + 1);
    assert!(matches!(
        verify("right horse").await,
        CredentialOutcome::Backoff {
            retry_after_seconds: 1
        }
    ));
    clock.set(NOW + 2);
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
        PasswordHashRuntime::with_policy(1, policy(8)).unwrap(),
        LoginBackoff::with_clock(
            cache,
            "test:login",
            LoginBackoffPolicy::new(1, 900, 2, 60).unwrap(),
            FixedClock::new(NOW),
        ),
        UsernamePolicy::ASCII_4_TO_16,
    )
    .await
    .unwrap();
    let long = "a".repeat(DEFAULT_MAX_IDENTIFIER_BYTES + 1);
    let taken = fixture.verifier.hasher.permits_taken_for_tests();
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
            assert_eq!(
                rejected(&fixture.verify(identifier, "right horse").await),
                Some(reason),
                "{identifier:?}"
            );
        }
    }
    assert!(read.try_recv().is_err(), "no backoff read or record");
    assert_eq!(fixture.lookups(), 0);
    assert_eq!(fixture.verifier.hasher.permits_taken_for_tests(), taken);
}
