//! Backend-independent login backoff scenarios, run against the memory cache and a real Redis.
//!
//! Every scenario drives an injected clock, so no test sleeps, and takes a fresh namespace so
//! scenarios sharing one (persistent) Redis never see each other's buckets. Failures count per
//! window-long epoch of that clock: during their own epoch and the next one.

use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use aster_forge_auth::{
    LoginBackoff, LoginBackoffDecision, LoginBackoffKey, LoginBackoffPolicy,
    MAX_LOGIN_BACKOFF_SECONDS,
};
use aster_forge_cache::CacheBackend;
use aster_forge_utils::time::{Clock, ManualClock};
use chrono::{DateTime, TimeDelta, Utc};

const WINDOW: i64 = 15 * 60;
/// Not aligned to a window, so scenarios do not start on an epoch boundary by accident.
const START: i64 = 1_800_000_123;

/// A manual clock reading `seconds` since the Unix epoch.
pub fn clock_at(seconds: i64) -> ManualClock {
    ManualClock::new(at(seconds))
}

/// `seconds` since the Unix epoch.
fn at(seconds: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(seconds, 0).expect("in range")
}

fn ip(value: &str) -> IpAddr {
    value.parse().unwrap()
}

fn key(identifier: &str, source: &str) -> LoginBackoffKey {
    LoginBackoffKey::new(&support_id(identifier), ip(source))
}

pub fn support_id(identifier: &str) -> aster_forge_validation::login::LoginIdentifier {
    aster_forge_validation::login::LoginIdentifier::parse(
        identifier,
        &aster_forge_validation::username::UsernamePolicy::ASCII_4_TO_16,
    )
    .unwrap()
}

const fn backoff(retry_after_seconds: u64) -> LoginBackoffDecision {
    LoginBackoffDecision::Backoff {
        retry_after_seconds,
    }
}

use LoginBackoffDecision::Allowed;

fn backoff_at(cache: &Arc<dyn CacheBackend>, namespace: &str, clock: &ManualClock) -> LoginBackoff {
    LoginBackoff::with_clock(
        Arc::clone(cache),
        namespace,
        LoginBackoffPolicy::default(),
        Arc::new(clock.clone()),
    )
}

/// The first epoch boundary after `seconds`.
fn boundary_after(seconds: i64) -> i64 {
    (seconds / WINDOW + 1) * WINDOW
}

/// Cache proxy counting each operation, to pin how much state a call touches.
#[derive(Default)]
pub struct OperationCounts {
    reads: AtomicUsize,
    increments: AtomicUsize,
    writes: AtomicUsize,
    deletes: AtomicUsize,
    deleted_keys: AtomicUsize,
}

impl OperationCounts {
    fn snapshot(&self) -> [usize; 5] {
        [
            self.reads.swap(0, Ordering::SeqCst),
            self.increments.swap(0, Ordering::SeqCst),
            self.writes.swap(0, Ordering::SeqCst),
            self.deletes.swap(0, Ordering::SeqCst),
            self.deleted_keys.swap(0, Ordering::SeqCst),
        ]
    }
}

struct CountingCache {
    inner: Arc<dyn CacheBackend>,
    counts: Arc<OperationCounts>,
}

#[async_trait::async_trait]
impl CacheBackend for CountingCache {
    fn backend_name(&self) -> &'static str {
        "counting"
    }

    async fn health_check(&self) -> aster_forge_cache::Result<()> {
        self.inner.health_check().await
    }

    async fn get_bytes(&self, key: &str) -> Option<Vec<u8>> {
        self.counts.reads.fetch_add(1, Ordering::SeqCst);
        self.inner.get_bytes(key).await
    }

    async fn take_bytes(&self, key: &str) -> Option<Vec<u8>> {
        self.counts.writes.fetch_add(1, Ordering::SeqCst);
        self.inner.take_bytes(key).await
    }

    async fn set_bytes(&self, key: &str, value: Vec<u8>, ttl_secs: Option<u64>) {
        self.counts.writes.fetch_add(1, Ordering::SeqCst);
        self.inner.set_bytes(key, value, ttl_secs).await;
    }

    async fn set_bytes_if_absent(&self, key: &str, value: Vec<u8>, ttl_secs: Option<u64>) -> bool {
        self.counts.writes.fetch_add(1, Ordering::SeqCst);
        self.inner.set_bytes_if_absent(key, value, ttl_secs).await
    }

    async fn increment(&self, key: &str, delta: u64, ttl_secs: Option<u64>) -> Option<u64> {
        self.counts.increments.fetch_add(1, Ordering::SeqCst);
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
        clock: &dyn aster_forge_utils::time::Clock,
        fallback: aster_forge_cache::GcraFallback,
    ) -> Result<aster_forge_cache::GcraOutcome, aster_forge_cache::GcraError> {
        self.inner
            .gcra_acquire(ready, key, limit, clock, fallback)
            .await
    }

    async fn delete(&self, key: &str) {
        self.counts.deletes.fetch_add(1, Ordering::SeqCst);
        self.counts.deleted_keys.fetch_add(1, Ordering::SeqCst);
        self.inner.delete(key).await;
    }

    async fn delete_many(&self, keys: &[String]) {
        self.counts.deletes.fetch_add(1, Ordering::SeqCst);
        self.counts
            .deleted_keys
            .fetch_add(keys.len(), Ordering::SeqCst);
        self.inner.delete_many(keys).await;
    }

    async fn invalidate_prefix(&self, prefix: &str) {
        self.counts.deletes.fetch_add(1, Ordering::SeqCst);
        self.inner.invalidate_prefix(prefix).await;
    }
}

fn counting(cache: Arc<dyn CacheBackend>) -> (Arc<dyn CacheBackend>, Arc<OperationCounts>) {
    let counts = Arc::new(OperationCounts::default());
    let proxy: Arc<dyn CacheBackend> = Arc::new(CountingCache {
        inner: cache,
        counts: Arc::clone(&counts),
    });
    (proxy, counts)
}

/// A bucket without failures is allowed, and checking it neither writes state nor reads more
/// than the deadline: `[reads, increments, writes, deletes, deleted keys]`.
pub async fn no_failures_are_allowed_and_checks_are_one_read(
    cache: Arc<dyn CacheBackend>,
    namespace: &str,
) {
    let (cache, counts) = counting(cache);
    let clock = clock_at(START);
    let guard = backoff_at(&cache, namespace, &clock);
    let alice = key("alice", "198.51.100.7");
    for _ in 0..3 {
        assert_eq!(guard.check(&alice).await, Allowed);
    }
    assert_eq!(counts.snapshot(), [3, 0, 0, 0, 0]);

    // A failure below the threshold: one increment, the two neighbouring epochs read, no write.
    assert_eq!(guard.record_failure(&alice).await, Allowed);
    assert_eq!(counts.snapshot(), [2, 1, 0, 0, 0]);
    guard.record_failure(&alice).await;
    counts.snapshot();
    // The failure that starts a backoff also writes the deadline.
    assert_eq!(guard.record_failure(&alice).await, backoff(2));
    assert_eq!(counts.snapshot(), [2, 1, 1, 0, 0]);
    // Still one read to check, now blocked.
    assert_eq!(guard.check(&alice).await, backoff(2));
    assert_eq!(counts.snapshot(), [1, 0, 0, 0, 0]);
    // A success clears the three counters and the deadline in one batch.
    guard.record_success(&alice).await;
    assert_eq!(counts.snapshot(), [0, 0, 0, 1, 4]);
    assert_eq!(guard.check(&alice).await, Allowed);
}

/// Two failures are allowed, the third starts 2 s, every further failure (each made once the
/// previous backoff ended) doubles it exactly, and the cap holds from the eighth on.
pub async fn threshold_schedule_and_cap(cache: Arc<dyn CacheBackend>, namespace: &str) {
    let clock = clock_at(START);
    let backoff_guard = backoff_at(&cache, namespace, &clock);
    let alice = key("alice", "198.51.100.7");

    assert_eq!(backoff_guard.check(&alice).await, Allowed);
    assert_eq!(backoff_guard.record_failure(&alice).await, Allowed);
    assert_eq!(backoff_guard.check(&alice).await, Allowed);
    assert_eq!(backoff_guard.record_failure(&alice).await, Allowed);
    assert_eq!(backoff_guard.check(&alice).await, Allowed);

    for expected in [2, 4, 8, 16, 32, 60, 60, 60, 60] {
        assert_eq!(
            backoff_guard.record_failure(&alice).await,
            backoff(expected)
        );
        assert_eq!(backoff_guard.check(&alice).await, backoff(expected));
        clock.advance(TimeDelta::seconds(i64::try_from(expected).unwrap() - 1));
        assert_eq!(
            backoff_guard.check(&alice).await,
            backoff(1),
            "one second before a {expected}s backoff ends"
        );
        clock.advance(TimeDelta::seconds(1));
        assert_eq!(
            backoff_guard.check(&alice).await,
            Allowed,
            "a {expected}s backoff ends exactly on time"
        );
    }
}

/// Deadline boundaries: one second before the deadline `retry_after` is 1, exactly at it and one
/// second after the attempt is allowed; `retry_after` is never 0 while blocked.
pub async fn deadline_boundaries_are_exact(cache: Arc<dyn CacheBackend>, namespace: &str) {
    let clock = clock_at(START);
    let guard = backoff_at(&cache, namespace, &clock);
    let alice = key("alice", "198.51.100.7");
    for _ in 0..7 {
        guard.record_failure(&alice).await;
        if let LoginBackoffDecision::Backoff {
            retry_after_seconds,
        } = guard.check(&alice).await
        {
            clock.advance(TimeDelta::seconds(
                i64::try_from(retry_after_seconds).unwrap(),
            ));
        }
    }
    // Seventh failure: 32 s. Walk every second of it.
    let deadline = clock.now().timestamp();
    assert_eq!(
        guard.check(&alice).await,
        Allowed,
        "the previous deadline has passed"
    );
    assert_eq!(
        guard.record_failure(&alice).await,
        backoff(60),
        "eighth failure: the cap"
    );
    let deadline = deadline + 60;
    for second in 0..60 {
        let now = clock.now().timestamp();
        let decision = guard.check(&alice).await;
        assert_eq!(
            decision,
            backoff(u64::try_from(deadline - now).unwrap()),
            "{second}"
        );
        clock.advance(TimeDelta::seconds(1));
    }
    assert_eq!(clock.now().timestamp(), deadline);
    assert_eq!(
        guard.check(&alice).await,
        Allowed,
        "exactly at the deadline"
    );
    clock.advance(TimeDelta::seconds(1));
    assert_eq!(
        guard.check(&alice).await,
        Allowed,
        "one second after the deadline"
    );
    assert_eq!(
        guard.record_failure(&alice).await,
        backoff(60),
        "ninth failure: still the cap"
    );
}

/// Checks during a backoff have no side effects: they are not counted and do not extend it, and
/// the next real failure continues the count where it stood.
pub async fn blocked_attempts_neither_count_nor_extend(
    cache: Arc<dyn CacheBackend>,
    namespace: &str,
) {
    let clock = clock_at(START);
    let guard = backoff_at(&cache, namespace, &clock);
    let alice = key("alice", "198.51.100.7");
    for _ in 0..2 {
        guard.record_failure(&alice).await;
    }
    assert_eq!(guard.record_failure(&alice).await, backoff(2));
    for _ in 0..50 {
        assert_eq!(guard.check(&alice).await, backoff(2));
    }
    clock.advance(TimeDelta::seconds(1));
    for _ in 0..50 {
        assert_eq!(guard.check(&alice).await, backoff(1));
    }
    clock.advance(TimeDelta::seconds(1));
    assert_eq!(guard.check(&alice).await, Allowed);
    assert_eq!(guard.record_failure(&alice).await, backoff(4));
}

/// A failure counts during its own epoch and the next: from the last second of an epoch it
/// still counts `window` seconds later and has expired a second after that; from the first
/// second of an epoch it counts for `2 × window − 1` seconds and has expired at `2 × window`.
pub async fn failures_count_for_one_to_two_windows(cache: Arc<dyn CacheBackend>, namespace: &str) {
    let boundary = boundary_after(START);
    let clock = clock_at(START);
    let guard = backoff_at(&cache, namespace, &clock);

    for (identifier, failed_at, third_at, expected) in [
        ("late-kept", boundary - 1, boundary + WINDOW - 1, backoff(2)),
        ("late-expired", boundary - 1, boundary + WINDOW, Allowed),
        (
            "early-kept",
            boundary,
            boundary + 2 * WINDOW - 1,
            backoff(2),
        ),
        ("early-expired", boundary, boundary + 2 * WINDOW, Allowed),
    ] {
        let bucket = key(identifier, "198.51.100.7");
        clock.set(at(failed_at));
        assert_eq!(guard.record_failure(&bucket).await, Allowed);
        assert_eq!(guard.record_failure(&bucket).await, Allowed);
        clock.set(at(third_at));
        assert_eq!(
            guard.record_failure(&bucket).await,
            expected,
            "{identifier}"
        );
    }

    // Window expiry resets the count: after two quiet windows a source starts from zero.
    let reset = key("reset", "198.51.100.7");
    clock.set(at(boundary));
    for _ in 0..8 {
        guard.record_failure(&reset).await;
    }
    assert_eq!(guard.check(&reset).await, backoff(60));
    clock.set(at(boundary + 2 * WINDOW));
    assert_eq!(guard.check(&reset).await, Allowed);
    assert_eq!(guard.record_failure(&reset).await, Allowed);
    assert_eq!(guard.record_failure(&reset).await, Allowed);
    assert_eq!(guard.record_failure(&reset).await, backoff(2));
}

/// A backoff that runs past the end of its epoch keeps its exact deadline, and the next failure
/// still counts the previous epoch's failures.
pub async fn a_window_ending_mid_backoff_keeps_the_deadline_and_the_count(
    cache: Arc<dyn CacheBackend>,
    namespace: &str,
) {
    let boundary = boundary_after(START);
    let clock = clock_at(boundary - 100);
    let guard = backoff_at(&cache, namespace, &clock);
    let alice = key("alice", "198.51.100.7");
    for _ in 0..6 {
        guard.record_failure(&alice).await;
    }
    clock.set(at(boundary - 10));
    assert_eq!(
        guard.record_failure(&alice).await,
        backoff(32),
        "seventh failure"
    );
    clock.set(at(boundary));
    assert_eq!(
        guard.check(&alice).await,
        backoff(22),
        "the new epoch keeps the deadline"
    );
    clock.set(at(boundary + 22));
    assert_eq!(guard.check(&alice).await, Allowed);
    assert_eq!(
        guard.record_failure(&alice).await,
        backoff(60),
        "seven failures from the previous epoch plus this one"
    );
}

/// A success resets that identifier and source only: other sources keep their count and backoff.
pub async fn success_resets_only_its_own_source(cache: Arc<dyn CacheBackend>, namespace: &str) {
    let clock = clock_at(START);
    let guard = backoff_at(&cache, namespace, &clock);
    let owner = key("alice", "198.51.100.7");
    let attacker = key("alice", "203.0.113.9");

    for _ in 0..2 {
        guard.record_failure(&owner).await;
    }
    assert_eq!(guard.record_failure(&owner).await, backoff(2));
    for _ in 0..2 {
        guard.record_failure(&attacker).await;
    }
    assert_eq!(guard.record_failure(&attacker).await, backoff(2));

    guard.record_success(&owner).await;
    assert_eq!(guard.check(&owner).await, Allowed);
    assert_eq!(guard.record_failure(&owner).await, Allowed);
    assert_eq!(guard.record_failure(&owner).await, Allowed);
    assert_eq!(guard.record_failure(&owner).await, backoff(2));

    assert_eq!(guard.check(&attacker).await, backoff(2));
    clock.advance(TimeDelta::seconds(2));
    assert_eq!(
        guard.record_failure(&attacker).await,
        backoff(4),
        "the owner's success must not hand the other source a fresh budget"
    );

    // A success with nothing recorded, or repeated, is harmless.
    let fresh = key("fresh", "198.51.100.7");
    guard.record_success(&fresh).await;
    guard.record_success(&fresh).await;
    assert_eq!(guard.check(&fresh).await, Allowed);
}

/// A source in backoff delays neither the same identifier from another source nor another
/// identifier from the same source.
pub async fn sources_and_identifiers_are_isolated(cache: Arc<dyn CacheBackend>, namespace: &str) {
    let clock = clock_at(START);
    let guard = backoff_at(&cache, namespace, &clock);
    let attacker = key("alice", "203.0.113.9");
    for _ in 0..8 {
        guard.record_failure(&attacker).await;
    }
    assert_eq!(guard.check(&attacker).await, backoff(60));

    for other in [
        key("alice", "198.51.100.7"),
        key("alice", "203.0.113.10"),
        key("bobby", "203.0.113.9"),
        key("alice", "2001:db8::1"),
    ] {
        assert_eq!(guard.check(&other).await, Allowed, "{other:?}");
        assert_eq!(guard.record_failure(&other).await, Allowed);
    }
}

/// Addresses in one IPv6 /64 share a bucket, another /64 does not, and an IPv4-mapped IPv6 address
/// shares the IPv4 address's bucket.
pub async fn ipv6_prefix_and_mapped_ipv4_buckets(cache: Arc<dyn CacheBackend>, namespace: &str) {
    let clock = clock_at(START);
    let guard = backoff_at(&cache, namespace, &clock);

    guard.record_failure(&key("alice", "2001:db8:1:2::1")).await;
    guard
        .record_failure(&key("alice", "2001:db8:1:2:aaaa::7"))
        .await;
    assert_eq!(
        guard
            .record_failure(&key("alice", "2001:db8:1:2:ffff:ffff:ffff:ffff"))
            .await,
        backoff(2)
    );
    assert_eq!(
        guard.check(&key("alice", "2001:db8:1:2::abcd")).await,
        backoff(2)
    );
    assert_eq!(guard.check(&key("alice", "2001:db8:1:3::1")).await, Allowed);
    assert_eq!(guard.check(&key("alice", "2001:db8:1::1")).await, Allowed);

    guard.record_failure(&key("bobby", "198.51.100.7")).await;
    guard
        .record_failure(&key("bobby", "::ffff:198.51.100.7"))
        .await;
    assert_eq!(
        guard.record_failure(&key("bobby", "198.51.100.7")).await,
        backoff(2)
    );
    assert_eq!(
        guard.check(&key("bobby", "::ffff:198.51.100.7")).await,
        backoff(2)
    );
    assert_eq!(guard.check(&key("bobby", "198.51.100.8")).await, Allowed);
}

/// Case and whitespace variants of one username are one identifier (#157): failures under
/// different spellings count in one bucket, and a success under any spelling clears it.
pub async fn case_variants_share_one_bucket(cache: Arc<dyn CacheBackend>, namespace: &str) {
    let clock = clock_at(START);
    let guard = backoff_at(&cache, namespace, &clock);
    guard.record_failure(&key("Alice", "198.51.100.7")).await;
    guard.record_failure(&key("ALICE", "198.51.100.7")).await;
    assert_eq!(
        guard.record_failure(&key(" alice ", "198.51.100.7")).await,
        backoff(2)
    );
    for variant in ["alice", " Alice", "Alice ", "ALICE"] {
        assert_eq!(
            guard.check(&key(variant, "198.51.100.7")).await,
            backoff(2),
            "{variant:?} is the same identifier"
        );
    }
    assert_eq!(guard.check(&key("bobby", "198.51.100.7")).await, Allowed);
    guard.record_success(&key("aLiCe", "198.51.100.7")).await;
    assert_eq!(guard.check(&key("Alice", "198.51.100.7")).await, Allowed);
}

/// `failures` concurrent failures (released together) are all counted: each observes a distinct
/// count, so exactly one starts the longest backoff; the deadline left is one of the racers'
/// (the last written), and the next failure escalates from the exact total.
pub async fn concurrent_failures_are_all_counted(cache: Arc<dyn CacheBackend>, namespace: &str) {
    let clock = clock_at(START);
    let guard = backoff_at(&cache, namespace, &clock);
    let policy = LoginBackoffPolicy::default();
    for failures in [2_u32, 3, 4, 5, 8, 12, 24] {
        for round in 0..3 {
            let bucket = key(&format!("burst-{failures}-{round}"), "198.51.100.7");
            let barrier = Arc::new(tokio::sync::Barrier::new(
                usize::try_from(failures).unwrap(),
            ));
            let tasks: Vec<_> = (0..failures)
                .map(|_| {
                    let guard = guard.clone();
                    let bucket = bucket.clone();
                    let barrier = Arc::clone(&barrier);
                    tokio::spawn(async move {
                        barrier.wait().await;
                        guard.record_failure(&bucket).await
                    })
                })
                .collect();
            let mut started = Vec::new();
            for task in tasks {
                started.push(task.await.unwrap());
            }
            let mut expected_started: Vec<_> = (1..=failures)
                .map(|count| policy.delay_for(count).map_or(Allowed, backoff))
                .collect();
            let sort_key = |decision: &LoginBackoffDecision| match decision {
                Allowed => 0,
                LoginBackoffDecision::Backoff {
                    retry_after_seconds,
                } => *retry_after_seconds,
            };
            started.sort_by_key(sort_key);
            expected_started.sort_by_key(sort_key);
            assert_eq!(
                started, expected_started,
                "{failures} concurrent, round {round}"
            );
            let left = guard.check(&bucket).await;
            assert!(
                started.contains(&left),
                "{failures} concurrent: {left:?} is one of the racers' backoffs"
            );
            clock.advance(TimeDelta::seconds(60));
            assert_eq!(
                guard.record_failure(&bucket).await,
                policy.delay_for(failures + 1).map_or(Allowed, backoff),
                "{failures} concurrent, then one more"
            );
            clock.advance(TimeDelta::seconds(60));
        }
    }
}

/// A success racing a failure (released together, many rounds) leaves a consistent bucket: at
/// most the racing failure survives, so the bucket is never blocked beyond that failure's own
/// backoff and the next failure counts from at most one.
pub async fn concurrent_success_and_failure_stay_consistent(
    cache: Arc<dyn CacheBackend>,
    namespace: &str,
) {
    let clock = clock_at(START);
    let guard = backoff_at(&cache, namespace, &clock);
    for round in 0..20 {
        let bucket = key(&format!("race-{round}"), "198.51.100.7");
        guard.record_failure(&bucket).await;
        guard.record_failure(&bucket).await;
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let success = tokio::spawn({
            let (guard, bucket, barrier) = (guard.clone(), bucket.clone(), Arc::clone(&barrier));
            async move {
                barrier.wait().await;
                guard.record_success(&bucket).await;
            }
        });
        let failure = tokio::spawn({
            let (guard, bucket, barrier) = (guard.clone(), bucket.clone(), Arc::clone(&barrier));
            async move {
                barrier.wait().await;
                guard.record_failure(&bucket).await
            }
        });
        success.await.unwrap();
        let raced = failure.await.unwrap();
        assert!(matches!(
            raced,
            Allowed
                | LoginBackoffDecision::Backoff {
                    retry_after_seconds: 2
                }
        ));
        let left = guard.check(&bucket).await;
        assert!(
            matches!(
                left,
                Allowed
                    | LoginBackoffDecision::Backoff {
                        retry_after_seconds: 2
                    }
            ),
            "{round}: {left:?}"
        );
        clock.advance(TimeDelta::seconds(2));
        assert_eq!(guard.check(&bucket).await, Allowed, "{round}");
        assert_eq!(
            guard.record_failure(&bucket).await,
            Allowed,
            "{round}: at most the racing failure survived the reset"
        );
    }
}

/// `retry_after_seconds` never exceeds the policy's maximum delay (and so never
/// `MAX_LOGIN_BACKOFF_SECONDS`), even when an instance whose clock runs ahead wrote the deadline.
pub async fn retry_after_is_clamped_to_the_maximum_delay(
    cache: Arc<dyn CacheBackend>,
    namespace: &str,
) {
    let ahead = clock_at(START + 100);
    let behind = clock_at(START);
    let fast = backoff_at(&cache, namespace, &ahead);
    let slow = backoff_at(&cache, namespace, &behind);
    let alice = key("alice", "198.51.100.7");
    for _ in 0..3 {
        fast.record_failure(&alice).await;
    }
    assert_eq!(fast.check(&alice).await, backoff(2));
    let seen = slow.check(&alice).await;
    assert_eq!(seen, backoff(60), "102 s ahead, clamped to the 60 s cap");
    let LoginBackoffDecision::Backoff {
        retry_after_seconds,
    } = seen
    else {
        unreachable!()
    };
    assert!((1..=MAX_LOGIN_BACKOFF_SECONDS).contains(&retry_after_seconds));
}

/// Two instances sharing a cache share buckets (as two servers on one Redis do), including the
/// success reset.
pub async fn instances_sharing_a_cache_share_buckets(
    cache: Arc<dyn CacheBackend>,
    namespace: &str,
) {
    let clock = clock_at(START);
    let first = backoff_at(&cache, namespace, &clock);
    let second = backoff_at(&cache, namespace, &clock);
    let alice = key("alice", "198.51.100.7");
    first.record_failure(&alice).await;
    second.record_failure(&alice).await;
    assert_eq!(first.record_failure(&alice).await, backoff(2));
    assert_eq!(second.check(&alice).await, backoff(2));
    second.record_success(&alice).await;
    assert_eq!(first.check(&alice).await, Allowed);

    // Another namespace is another surface with its own buckets.
    let other_namespace = format!("{namespace}:other");
    let other = backoff_at(&cache, &other_namespace, &clock);
    for _ in 0..3 {
        first.record_failure(&alice).await;
    }
    assert_eq!(other.check(&alice).await, Allowed);
}

/// A custom policy follows its own threshold, window and cap.
pub async fn custom_policy(cache: Arc<dyn CacheBackend>, namespace: &str) {
    let window = 10;
    let epoch_start = (START / window + 1) * window;
    let clock = clock_at(epoch_start);
    let policy = LoginBackoffPolicy::new(1, 10, 1, 4).unwrap();
    let guard = LoginBackoff::with_clock(
        Arc::clone(&cache),
        namespace,
        policy,
        Arc::new(clock.clone()),
    );
    let alice = key("alice", "198.51.100.7");
    for expected in [1, 2, 4, 4] {
        assert_eq!(guard.record_failure(&alice).await, backoff(expected));
        clock.advance(TimeDelta::seconds(i64::try_from(expected).unwrap()));
        assert_eq!(guard.check(&alice).await, Allowed);
    }
    // Two epochs later every earlier failure has expired.
    clock.set(at(epoch_start + 3 * window));
    assert_eq!(guard.record_failure(&alice).await, backoff(1));
}

/// A clock that steps backwards keeps counting in its epoch, and a clock before the Unix epoch
/// fails open without touching the cache at all.
pub async fn clock_edge_cases(cache: Arc<dyn CacheBackend>, namespace: &str) {
    let clock = clock_at(START + 100);
    let guard = backoff_at(&cache, namespace, &clock);
    let alice = key("alice", "198.51.100.7");
    guard.record_failure(&alice).await;
    guard.record_failure(&alice).await;
    clock.set(at(START + 90));
    assert_eq!(guard.record_failure(&alice).await, backoff(2));

    let (counted, counts) = counting(Arc::clone(&cache));
    let before_epoch = clock_at(-5);
    let broken = backoff_at(&counted, namespace, &before_epoch);
    let bob = key("bobby", "198.51.100.7");
    for _ in 0..5 {
        assert_eq!(broken.record_failure(&bob).await, Allowed);
    }
    assert_eq!(broken.check(&bob).await, Allowed);
    broken.record_success(&bob).await;
    assert_eq!(
        counts.snapshot(),
        [0, 0, 0, 0, 0],
        "nothing read or written"
    );
    assert_eq!(guard.record_failure(&bob).await, Allowed);
}

/// Cache proxy whose first `set_bytes` (a backoff write) parks until released, to force a
/// writer that counted fewer failures to land after one that counted more.
struct ParkFirstBackoffWrite {
    inner: Arc<dyn CacheBackend>,
    parked: tokio::sync::Notify,
    release: tokio::sync::Semaphore,
    first: AtomicBool,
}

#[async_trait::async_trait]
impl CacheBackend for ParkFirstBackoffWrite {
    fn backend_name(&self) -> &'static str {
        "park-first-write"
    }

    async fn health_check(&self) -> aster_forge_cache::Result<()> {
        self.inner.health_check().await
    }

    async fn get_bytes(&self, key: &str) -> Option<Vec<u8>> {
        self.inner.get_bytes(key).await
    }

    async fn take_bytes(&self, key: &str) -> Option<Vec<u8>> {
        self.inner.take_bytes(key).await
    }

    async fn set_bytes(&self, key: &str, value: Vec<u8>, ttl_secs: Option<u64>) {
        if self.first.swap(false, Ordering::SeqCst) {
            self.parked.notify_one();
            self.release.acquire().await.unwrap().forget();
        }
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
        clock: &dyn aster_forge_utils::time::Clock,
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

/// The third failure parks after counting and before writing its 2 s deadline while the fourth
/// writes 4 s: the deadline written last is left (2 s), but the count is exact, so the next
/// failure applies the fifth step (8 s).
pub async fn a_late_deadline_write_never_loses_the_count(
    cache: Arc<dyn CacheBackend>,
    namespace: &str,
) {
    let proxy = Arc::new(ParkFirstBackoffWrite {
        inner: cache,
        parked: tokio::sync::Notify::new(),
        release: tokio::sync::Semaphore::new(0),
        first: AtomicBool::new(true),
    });
    let clock = clock_at(START);
    let guard = LoginBackoff::with_clock(
        Arc::clone(&proxy) as Arc<dyn CacheBackend>,
        namespace,
        LoginBackoffPolicy::default(),
        Arc::new(clock.clone()),
    );
    let alice = key("alice", "198.51.100.7");
    guard.record_failure(&alice).await;
    guard.record_failure(&alice).await;

    let parked = proxy.parked.notified();
    let slow = tokio::spawn({
        let guard = guard.clone();
        let alice = alice.clone();
        async move { guard.record_failure(&alice).await }
    });
    parked.await;
    assert_eq!(guard.record_failure(&alice).await, backoff(4));
    proxy.release.add_permits(1);
    assert_eq!(slow.await.unwrap(), backoff(2));
    assert_eq!(
        guard.check(&alice).await,
        backoff(2),
        "the last write is left"
    );
    clock.advance(TimeDelta::seconds(2));
    assert_eq!(
        guard.record_failure(&alice).await,
        backoff(8),
        "the count stayed exact"
    );
}

/// Two instances share a cache, one clock 15 s behind the other, across an epoch boundary: the
/// slow instance still counts the failures the fast one wrote in the next epoch, and its success
/// reset clears them.
pub async fn clock_skew_across_an_epoch_boundary(cache: Arc<dyn CacheBackend>, namespace: &str) {
    let boundary = (START / WINDOW + 1) * WINDOW;
    let fast_clock = clock_at(boundary + 10);
    let slow_clock = clock_at(boundary - 5);
    let fast = backoff_at(&cache, namespace, &fast_clock);
    let slow = backoff_at(&cache, namespace, &slow_clock);
    let alice = key("alice", "198.51.100.7");

    assert_eq!(fast.record_failure(&alice).await, Allowed);
    assert_eq!(fast.record_failure(&alice).await, Allowed);
    assert_eq!(
        slow.record_failure(&alice).await,
        backoff(2),
        "failures stamped in the next epoch still count"
    );

    slow.record_success(&alice).await;
    assert_eq!(fast.check(&alice).await, Allowed);
    assert_eq!(fast.record_failure(&alice).await, Allowed);
    assert_eq!(
        fast.record_failure(&alice).await,
        Allowed,
        "the success reset cleared the next epoch's slots too"
    );

    // A single clock stepping back across the boundary behaves the same.
    let stepping = clock_at(boundary + 3);
    let guard = backoff_at(&cache, namespace, &stepping);
    let bob = key("bobby", "198.51.100.7");
    guard.record_failure(&bob).await;
    guard.record_failure(&bob).await;
    stepping.set(at(boundary - 3));
    assert_eq!(guard.record_failure(&bob).await, backoff(2));
}

/// A `record_failure` dropped after claiming its slot but before writing its backoff still counts
/// the failure; the bucket stays open until the next failure writes the longer backoff.
pub async fn cancelled_failure_counts_without_a_backoff(
    cache: Arc<dyn CacheBackend>,
    namespace: &str,
) {
    let proxy = Arc::new(ParkFirstBackoffWrite {
        inner: cache,
        parked: tokio::sync::Notify::new(),
        release: tokio::sync::Semaphore::new(0),
        first: AtomicBool::new(true),
    });
    let guard = LoginBackoff::with_clock(
        Arc::clone(&proxy) as Arc<dyn CacheBackend>,
        namespace,
        LoginBackoffPolicy::default(),
        Arc::new(clock_at(START)),
    );
    let alice = key("alice", "198.51.100.7");
    guard.record_failure(&alice).await;
    guard.record_failure(&alice).await;

    let parked = proxy.parked.notified();
    let cancelled = tokio::spawn({
        let guard = guard.clone();
        let alice = alice.clone();
        async move { guard.record_failure(&alice).await }
    });
    parked.await;
    cancelled.abort();
    assert!(cancelled.await.unwrap_err().is_cancelled());

    assert_eq!(guard.check(&alice).await, Allowed);
    assert_eq!(
        guard.record_failure(&alice).await,
        backoff(4),
        "the cancelled failure was counted"
    );
    assert_eq!(guard.check(&alice).await, backoff(4));
}

/// A source that keeps failing at the cap, one failure per capped backoff, stays at the cap: an
/// epoch has room for all of them, so when the earliest leave the window the later ones still
/// count instead of handing out a fresh budget.
pub async fn source_failing_at_the_cap_stays_at_the_cap(
    cache: Arc<dyn CacheBackend>,
    namespace: &str,
) {
    let window = 10;
    let epoch_start = (START / window + 1) * window;
    let clock = clock_at(epoch_start);
    let policy = LoginBackoffPolicy::new(3, 10, 1, 1).unwrap();
    let guard = LoginBackoff::with_clock(
        Arc::clone(&cache),
        namespace,
        policy,
        Arc::new(clock.clone()),
    );
    let alice = key("alice", "198.51.100.7");

    assert_eq!(guard.record_failure(&alice).await, Allowed);
    assert_eq!(guard.record_failure(&alice).await, Allowed);
    assert_eq!(guard.record_failure(&alice).await, backoff(1));
    // One failure per second as each 1 s backoff ends, all in the same (full) epoch.
    for second in 1..window {
        clock.set(at(epoch_start + second));
        assert_eq!(guard.check(&alice).await, Allowed);
        assert_eq!(guard.record_failure(&alice).await, backoff(1), "{second}");
    }
    // Next epoch: the three failures at second 0 have left the window, seconds 1..=9 have not.
    clock.set(at(epoch_start + window));
    assert_eq!(
        guard.record_failure(&alice).await,
        backoff(1),
        "recent failures from the full epoch still count"
    );
    // A full window after the last of them, the source starts over.
    clock.set(at(epoch_start + 2 * window + 1));
    assert_eq!(guard.record_failure(&alice).await, Allowed);
}

/// The longest window and delay a policy accepts become cache TTLs every backend can represent:
/// the backoff still engages and lasts instead of expiring at once.
pub async fn longest_accepted_durations_still_back_off(
    cache: Arc<dyn CacheBackend>,
    namespace: &str,
) {
    let longest = aster_forge_auth::MAX_LOGIN_BACKOFF_SECONDS;
    let initial = longest.div_ceil(1 << aster_forge_auth::MAX_LOGIN_BACKOFF_DOUBLINGS);
    let policy = LoginBackoffPolicy::new(3, longest, initial, longest).unwrap();
    let clock = clock_at(START);
    let guard = LoginBackoff::with_clock(
        Arc::clone(&cache),
        namespace,
        policy,
        Arc::new(clock.clone()),
    );
    let alice = key("alice", "198.51.100.7");
    guard.record_failure(&alice).await;
    guard.record_failure(&alice).await;
    assert_eq!(guard.record_failure(&alice).await, backoff(initial));
    assert_eq!(guard.check(&alice).await, backoff(initial));
    clock.advance(TimeDelta::seconds(i64::try_from(initial).unwrap()));
    assert_eq!(guard.record_failure(&alice).await, backoff(initial * 2));
    assert_eq!(guard.check(&alice).await, backoff(initial * 2));
}

/// With the default policy, a source that fails every time its backoff ends ramps to 60 s and
/// then gets exactly 60 s for three whole windows, across epoch boundaries: each epoch has room
/// for every failure it admits.
pub async fn default_policy_holds_a_persistent_source_at_the_cap(
    cache: Arc<dyn CacheBackend>,
    namespace: &str,
) {
    let clock = clock_at(START);
    let guard = backoff_at(&cache, namespace, &clock);
    let alice = key("alice", "198.51.100.7");
    guard.record_failure(&alice).await;
    guard.record_failure(&alice).await;
    let mut delay = 0;
    for expected in [2, 4, 8, 16, 32, 60] {
        clock.advance(TimeDelta::seconds(delay));
        assert_eq!(guard.record_failure(&alice).await, backoff(expected));
        delay = i64::try_from(expected).unwrap();
    }
    let end = clock.now().timestamp() + 3 * WINDOW;
    while clock.now().timestamp() < end {
        clock.advance(TimeDelta::seconds(60));
        assert_eq!(guard.check(&alice).await, Allowed);
        assert_eq!(
            guard.record_failure(&alice).await,
            backoff(60),
            "{} s after the start",
            clock.now().timestamp() - START
        );
    }
}

/// Runs every scenario on caches from `cache`, each in its own namespace below `prefix`.
pub async fn run_all<F, Fut>(prefix: &str, cache: F)
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Arc<dyn CacheBackend>>,
{
    macro_rules! scenario {
        ($name:ident) => {
            $name(cache().await, &format!("{prefix}:{}", stringify!($name))).await
        };
    }
    scenario!(no_failures_are_allowed_and_checks_are_one_read);
    scenario!(threshold_schedule_and_cap);
    scenario!(deadline_boundaries_are_exact);
    scenario!(blocked_attempts_neither_count_nor_extend);
    scenario!(failures_count_for_one_to_two_windows);
    scenario!(a_window_ending_mid_backoff_keeps_the_deadline_and_the_count);
    scenario!(success_resets_only_its_own_source);
    scenario!(sources_and_identifiers_are_isolated);
    scenario!(ipv6_prefix_and_mapped_ipv4_buckets);
    scenario!(case_variants_share_one_bucket);
    scenario!(concurrent_failures_are_all_counted);
    scenario!(concurrent_success_and_failure_stay_consistent);
    scenario!(instances_sharing_a_cache_share_buckets);
    scenario!(custom_policy);
    scenario!(clock_edge_cases);
    scenario!(a_late_deadline_write_never_loses_the_count);
    scenario!(clock_skew_across_an_epoch_boundary);
    scenario!(retry_after_is_clamped_to_the_maximum_delay);
    scenario!(cancelled_failure_counts_without_a_backoff);
    scenario!(source_failing_at_the_cap_stays_at_the_cap);
    scenario!(longest_accepted_durations_still_back_off);
    scenario!(default_policy_holds_a_persistent_source_at_the_cap);
}
