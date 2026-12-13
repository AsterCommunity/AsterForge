//! Backend-independent login backoff scenarios, run against the memory cache and a real Redis.
//!
//! Every scenario drives an injected clock, so no test sleeps, and takes a fresh namespace so
//! scenarios sharing one (persistent) Redis never see each other's buckets. Failures count per
//! window-long epoch of that clock: during their own epoch and the next one.
#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use aster_forge_utils::reverse_dns::ReverseDns;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use aster_forge_auth::credentials::{
    BackoffSecondsBounds, LoginBackoff, LoginBackoffDecision, LoginBackoffKey, LoginBackoffPolicy,
};
use aster_forge_cache::CacheBackend;
use aster_forge_utils::setting::Bounds as _;
use aster_forge_utils::time::{ManualClock, TimeSource};
use chrono::{DateTime, TimeDelta, Utc};

const WINDOW: i64 = 15 * 60;
/// Not aligned to a window, so scenarios do not start on an epoch boundary by accident.
const START: i64 = 1_800_000_123;

/// A manual clock reading `seconds` since the Unix epoch.
pub fn clock_at(seconds: i64) -> ManualClock {
    ManualClock::new(at(seconds))
}

/// The Unix seconds `clock` reads: the time the test set on its own source.
#[expect(
    clippy::disallowed_methods,
    reason = "the test reads the time it set on its own ManualClock"
)]
pub fn seconds_of(clock: &ManualClock) -> i64 {
    clock.now().timestamp()
}

/// `seconds` since the Unix epoch.
fn at(seconds: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(seconds, 0).expect("in range")
}

fn key(identifier: &str, source: &str) -> LoginBackoffKey {
    LoginBackoffKey::new(&support_id(identifier), client(source))
}

pub fn support_id(identifier: &str) -> aster_forge_validation::identity::login::LoginIdentifier {
    aster_forge_validation::identity::login::LoginIdentifier::parse(
        identifier,
        &aster_forge_validation::identity::username::UsernamePolicy::ASCII_4_TO_16,
    )
    .unwrap()
}

const fn backoff(retry_after_seconds: u64) -> LoginBackoffDecision {
    LoginBackoffDecision::Backoff {
        retry_after_seconds,
    }
}

use LoginBackoffDecision::Allowed;

/// An attempt bucket these scenarios never empty: 5 at once, then one every 2 seconds.
pub fn attempt_bucket() -> aster_forge_auth::credentials::AttemptBucket {
    aster_forge_auth::credentials::AttemptBucket {
        limit: aster_forge_cache::GcraLimitConfig::new(
            std::num::NonZeroU64::new(2).unwrap(),
            std::num::NonZeroU32::new(5).unwrap(),
        )
        .unwrap(),
        fallback: aster_forge_cache::GcraFallback::Local,
    }
}

/// The products' schedule (the `DEFAULT_LOGIN_BACKOFF_*` constants) with [`attempt_bucket`]: the
/// one policy helper of these scenarios.
pub fn policy() -> LoginBackoffPolicy {
    LoginBackoffPolicy::new(
        aster_forge_auth::credentials::DEFAULT_LOGIN_BACKOFF_THRESHOLD,
        aster_forge_auth::credentials::DEFAULT_LOGIN_BACKOFF_WINDOW,
        aster_forge_auth::credentials::DEFAULT_LOGIN_BACKOFF_INITIAL_DELAY,
        aster_forge_auth::credentials::DEFAULT_LOGIN_BACKOFF_MAX_DELAY,
        attempt_bucket(),
    )
    .unwrap()
}

/// A memory GCRA limiter for the attempt buckets, which these scenarios never empty.
pub async fn limiter() -> aster_forge_cache::GcraLimiter {
    aster_forge_cache::GcraLimiter::new(
        Arc::new(aster_forge_cache::MemoryCache::new(
            60,
            aster_forge_cache::CacheMetrics::disabled(),
        )),
        aster_forge_cache::RedisEvictionPolicy::RequireNoEviction,
        Arc::new(aster_forge_utils::time::SystemClock),
    )
    .await
    .unwrap()
}

async fn backoff_at(
    cache: &Arc<dyn CacheBackend>,
    namespace: &ReverseDns,
    clock: &ManualClock,
) -> LoginBackoff {
    LoginBackoff::new(
        Arc::clone(cache),
        limiter().await,
        namespace.clone(),
        policy(),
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
    fn scope(&self) -> aster_forge_cache::CacheScope {
        self.inner.scope()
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

    async fn set_bytes_if_absent(
        &self,
        key: &str,
        value: Vec<u8>,
        ttl_secs: Option<u64>,
    ) -> aster_forge_cache::SetIfAbsent {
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
        clock: &dyn aster_forge_utils::time::TimeSource,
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

    async fn lookup_in_group(
        &self,
        group: &aster_forge_cache::CacheGroup,
        leaf: &str,
    ) -> aster_forge_cache::GroupLookup {
        self.inner.lookup_in_group(group, leaf).await
    }
    async fn fill_in_group(
        &self,
        fill: aster_forge_cache::GroupFill,
        value: Vec<u8>,
        ttl_secs: Option<u64>,
    ) -> aster_forge_cache::FillOutcome {
        self.inner.fill_in_group(fill, value, ttl_secs).await
    }
    async fn delete_in_group(&self, group: &aster_forge_cache::CacheGroup, leaves: &[&str]) {
        self.counts.deletes.fetch_add(1, Ordering::SeqCst);
        self.inner.delete_in_group(group, leaves).await;
    }
    async fn invalidate_group(&self, group: &aster_forge_cache::CacheGroup) {
        self.counts.deletes.fetch_add(1, Ordering::SeqCst);
        self.inner.invalidate_group(group).await;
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

/// Runs every scenario on caches from `cache`, each in its own namespace below `prefix`.
pub async fn run_all<F, Fut>(prefix: &ReverseDns, cache: F)
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Arc<dyn CacheBackend>>,
{
    macro_rules! scenario {
        ($name:ident) => {
            $name(cache().await, &prefix.join(stringify!($name)).unwrap()).await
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

mod buckets;
mod edges;
mod schedule;

use buckets::{
    case_variants_share_one_bucket, concurrent_failures_are_all_counted,
    concurrent_success_and_failure_stay_consistent, ipv6_prefix_and_mapped_ipv4_buckets,
    sources_and_identifiers_are_isolated,
};
use edges::{
    a_late_deadline_write_never_loses_the_count, cancelled_failure_counts_without_a_backoff,
    clock_edge_cases, clock_skew_across_an_epoch_boundary, custom_policy,
    default_policy_holds_a_persistent_source_at_the_cap, instances_sharing_a_cache_share_buckets,
    longest_accepted_durations_still_back_off, retry_after_is_clamped_to_the_maximum_delay,
    source_failing_at_the_cap_stays_at_the_cap,
};
use schedule::{
    a_window_ending_mid_backoff_keeps_the_deadline_and_the_count,
    blocked_attempts_neither_count_nor_extend, deadline_boundaries_are_exact,
    failures_count_for_one_to_two_windows, no_failures_are_allowed_and_checks_are_one_read,
    success_resets_only_its_own_source, threshold_schedule_and_cap,
};

/// `value` as a request's resolved client address (no trusted proxies: the peer is the client).
pub fn client(value: &str) -> aster_forge_utils::net::ClientAddress {
    aster_forge_utils::net::TrustedProxies::default().client_address(value.parse().unwrap(), [])
}
