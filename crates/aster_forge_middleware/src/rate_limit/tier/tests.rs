//! Tier mode selection, the shared mode's decisions, outage behaviour, logging, metrics and key
//! hashing, on deterministic stand-ins for the cache (the Redis set runs the real one).
#![expect(
    clippy::indexing_slicing,
    clippy::let_underscore_must_use,
    reason = "test code: a panic fails the test"
)]

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::num::{NonZeroU32, NonZeroU64};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aster_forge_cache::{
    CacheBackend, CacheMetrics, CacheScope, GcraError, GcraFallback, GcraLimit, GcraLimitConfig,
    GcraLimiter, GcraOutcome, GcraReady, GcraSource, MemoryCache, RedisEvictionPolicy,
};
use aster_forge_logging::Level;
use aster_forge_logging::test_support::CapturedLogs;
use aster_forge_utils::reverse_dns::ReverseDns;
use aster_forge_utils::time::{ManualClock, TimeSource};
use governor::clock::DefaultClock;

use super::{RateLimitKey, RateLimitTier, TierLimiter, shared_bucket};
use crate::rate_limit::{
    RateLimitEvent, RateLimitMetrics, RateLimitMetricsRecorder, RateLimitOutcome,
    RateLimitRejectionReason, RateLimitSource,
};

/// The tier id the unit tests use.
pub(crate) const TEST_TIER: ReverseDns = ReverseDns::new("com.astercosm.forge.test.rate-limit");

/// A GCRA limiter on a fresh memory cache: the in-process mode.
pub(crate) fn memory_limiter() -> GcraLimiter {
    let cache: Arc<dyn CacheBackend> = Arc::new(MemoryCache::new(60, CacheMetrics::disabled()));
    futures::executor::block_on(GcraLimiter::new(
        cache,
        RedisEvictionPolicy::RequireNoEviction,
        std::sync::Arc::new(aster_forge_utils::time::SystemClock),
    ))
    .unwrap()
}

/// [`TEST_TIER`] with `limit`, falling back locally, counting nothing.
pub(crate) fn tier(limit: GcraLimitConfig) -> RateLimitTier {
    RateLimitTier::new(
        TEST_TIER,
        limit,
        GcraFallback::Local,
        RateLimitMetrics::disabled(),
    )
}

fn limit(seconds_per_request: u64, burst: u32) -> GcraLimitConfig {
    GcraLimitConfig::new(
        NonZeroU64::new(seconds_per_request).unwrap(),
        NonZeroU32::new(burst).unwrap(),
    )
    .unwrap()
}

/// What the stand-in shared store does on the next acquisitions.
#[derive(Clone, Copy, PartialEq, Eq)]
enum StoreState {
    Up,
    /// Unavailable: the caller's fallback applies, as `RedisCache` does during an outage.
    Down,
    /// Answers with a deterministic command error, which never falls back.
    Broken,
}

/// One instance's view of a shared store: the "Redis" every instance shares (a memory cache) and
/// this instance's local fallback, deciding as `RedisCache` does.
struct SharedStore {
    shared: Arc<MemoryCache>,
    local: MemoryCache,
    state: Mutex<StoreState>,
    buckets: Mutex<Vec<String>>,
}

impl SharedStore {
    fn instance(shared: &Arc<MemoryCache>) -> Arc<Self> {
        Arc::new(Self {
            shared: Arc::clone(shared),
            local: MemoryCache::new(60, CacheMetrics::disabled()),
            state: Mutex::new(StoreState::Up),
            buckets: Mutex::new(Vec::new()),
        })
    }

    fn set(&self, state: StoreState) {
        *self.state.lock().unwrap() = state;
    }
}

#[async_trait::async_trait]
impl CacheBackend for SharedStore {
    fn backend_name(&self) -> &'static str {
        "shared_stand_in"
    }
    fn scope(&self) -> CacheScope {
        CacheScope::Shared
    }
    async fn health_check(&self) -> aster_forge_cache::Result<()> {
        Ok(())
    }
    async fn get_bytes(&self, _key: &str) -> Option<Vec<u8>> {
        None
    }
    async fn take_bytes(&self, _key: &str) -> Option<Vec<u8>> {
        None
    }
    async fn set_bytes(&self, _key: &str, _value: Vec<u8>, _ttl_secs: Option<u64>) {}
    async fn set_bytes_if_absent(
        &self,
        _key: &str,
        _value: Vec<u8>,
        _ttl_secs: Option<u64>,
    ) -> aster_forge_cache::SetIfAbsent {
        aster_forge_cache::SetIfAbsent::NotClaimed
    }
    async fn increment(&self, _key: &str, _delta: u64, _ttl_secs: Option<u64>) -> Option<u64> {
        None
    }
    async fn check_gcra_support(
        &self,
        _eviction: RedisEvictionPolicy,
    ) -> Result<(), aster_forge_cache::GcraStartupError> {
        Ok(())
    }
    async fn gcra_acquire(
        &self,
        ready: &GcraReady,
        key: &str,
        limit: GcraLimit,
        clock: &dyn TimeSource,
        fallback: GcraFallback,
    ) -> Result<GcraOutcome, GcraError> {
        self.buckets.lock().unwrap().push(key.to_owned());
        let state = *self.state.lock().unwrap();
        match (state, fallback) {
            (StoreState::Up, _) => {
                self.shared
                    .gcra_acquire(ready, key, limit, clock, fallback)
                    .await
            }
            (StoreState::Broken, _) => Err(GcraError::CommandFailed),
            (StoreState::Down, GcraFallback::Refuse) => Err(GcraError::Unavailable),
            (StoreState::Down, GcraFallback::Local) => {
                let local = self
                    .local
                    .gcra_acquire(ready, key, limit, clock, fallback)
                    .await?;
                Ok(GcraOutcome::new(
                    local.decision(),
                    GcraSource::LocalFallback,
                ))
            }
        }
    }
    async fn delete(&self, _key: &str) {}
    async fn lookup_in_group(
        &self,
        _group: &aster_forge_cache::CacheGroup,
        _leaf: &str,
    ) -> aster_forge_cache::GroupLookup {
        aster_forge_cache::GroupLookup::uncached()
    }
    async fn fill_in_group(
        &self,
        _fill: aster_forge_cache::GroupFill,
        _value: Vec<u8>,
        _ttl_secs: Option<u64>,
    ) -> aster_forge_cache::FillOutcome {
        aster_forge_cache::FillOutcome::NotStored
    }
    async fn delete_in_group(&self, _group: &aster_forge_cache::CacheGroup, _leaves: &[&str]) {}
    async fn invalidate_group(&self, _group: &aster_forge_cache::CacheGroup) {}
}

const T0_MILLIS: i64 = 1_800_000_000_000;

fn manual_clock() -> ManualClock {
    ManualClock::new(chrono::DateTime::from_timestamp_millis(T0_MILLIS).unwrap())
}

async fn shared_limiter(store: &Arc<SharedStore>, clock: &ManualClock) -> GcraLimiter {
    let cache: Arc<dyn CacheBackend> = store.clone();
    GcraLimiter::new(
        cache,
        RedisEvictionPolicy::RequireNoEviction,
        Arc::new(clock.clone()),
    )
    .await
    .unwrap()
}

#[derive(Default)]
struct Recorded {
    events: Mutex<Vec<(String, RateLimitOutcome, RateLimitSource)>>,
}

impl RateLimitMetricsRecorder for Recorded {
    fn record(&self, event: RateLimitEvent<'_>) {
        self.events.lock().unwrap().push((
            event.tier().as_str().to_owned(),
            event.outcome(),
            event.source(),
        ));
    }
}

impl Recorded {
    fn take(&self) -> Vec<(RateLimitOutcome, RateLimitSource)> {
        self.events
            .lock()
            .unwrap()
            .drain(..)
            .map(|(tier, outcome, source)| {
                assert_eq!(tier, TEST_TIER.as_str());
                (outcome, source)
            })
            .collect()
    }
}

fn counted_tier(limit: GcraLimitConfig, fallback: GcraFallback) -> (Arc<Recorded>, RateLimitTier) {
    let recorded = Arc::new(Recorded::default());
    let tier = RateLimitTier::new(
        TEST_TIER,
        limit,
        fallback,
        RateLimitMetrics::new(recorded.clone()),
    );
    (recorded, tier)
}

fn ready_events(logs: &CapturedLogs) -> Vec<aster_forge_logging::test_support::CapturedEvent> {
    logs.events()
        .into_iter()
        .filter(|event| event.message == "rate limit tier ready")
        .collect()
}

/// A memory cache selects the in-process limiter and logs that choice once at INFO; every
/// decision is counted as `process`.
#[tokio::test]
async fn a_memory_cache_selects_the_in_process_limiter() {
    let logs = CapturedLogs::new();
    let (recorded, tier) = counted_tier(limit(60, 2), GcraFallback::Refuse);
    let limiter: TierLimiter<String, DefaultClock> =
        logs.capture(|| TierLimiter::new(&memory_limiter(), tier, DefaultClock::default()));
    let ready = ready_events(&logs);
    assert_eq!(ready.len(), 1);
    assert_eq!(ready[0].level, Level::Info);
    assert_eq!(ready[0].field("backend"), Some("memory"));
    assert_eq!(ready[0].field("scope"), Some("process"));
    assert_eq!(ready[0].field("fallback"), Some("refuse"));
    assert_eq!(ready[0].field("rate_limit_tier"), Some(TEST_TIER.as_str()));

    let key = "client".to_owned();
    assert!(limiter.check(&key).await.is_ok());
    assert!(limiter.check(&key).await.is_ok());
    let rejection = limiter.check(&key).await.unwrap_err();
    assert_eq!(rejection.retry_after_seconds(), 60);
    assert_eq!(rejection.reason(), RateLimitRejectionReason::QuotaExhausted);
    assert_eq!(
        crate::rate_limit::sweep_probe::SweepProbe::new().retained_keys(|| limiter.retain_recent()),
        1
    );
    assert_eq!(
        recorded.take(),
        [
            (RateLimitOutcome::Admitted, RateLimitSource::Process),
            (RateLimitOutcome::Admitted, RateLimitSource::Process),
            (RateLimitOutcome::Limited, RateLimitSource::Process),
        ]
    );
}

/// A Redis configuration whose Redis is unreachable at startup still builds the Redis cache, on
/// its local fallback (#614): the tier is shared, and each request takes the tier's fallback
/// until Redis answers, as during a runtime outage. Only an unavailable Redis gets there (#388),
/// so this needs the cache's `redis` feature.
#[cfg(feature = "shared-rate-limit-redis-tests")]
#[tokio::test]
async fn a_redis_unreachable_at_startup_selects_the_shared_limiter() {
    let cache = aster_forge_cache::create_cache(
        &aster_forge_cache::CacheConfig {
            backend: "redis".to_owned(),
            endpoint: "redis://127.0.0.1:1".into(),
            default_ttl: 60,
        },
        aster_forge_cache::CacheBackendFailurePolicy::FallbackToMemory,
        CacheMetrics::disabled(),
    )
    .await
    .unwrap();
    let gcra = GcraLimiter::new(
        cache,
        RedisEvictionPolicy::RequireNoEviction,
        std::sync::Arc::new(aster_forge_utils::time::SystemClock),
    )
    .await
    .unwrap();
    let logs = CapturedLogs::new();
    let _limiter: TierLimiter<IpAddr, DefaultClock> =
        logs.capture(|| TierLimiter::new(&gcra, tier(limit(60, 1)), DefaultClock::default()));
    let ready = ready_events(&logs);
    assert_eq!(ready[0].field("scope"), Some("shared"));
    assert_eq!(ready[0].field("backend"), Some("redis"));
}

/// A shared cache selects the cache's GCRA: one acquisition per request, a burst then limited
/// with the GCRA's retry hint rounded up to whole seconds, and refilled after one period.
#[tokio::test]
async fn a_shared_cache_selects_the_cache_gcra() {
    let shared = Arc::new(MemoryCache::new(60, CacheMetrics::disabled()));
    let store = SharedStore::instance(&shared);
    let clock = manual_clock();
    let gcra = shared_limiter(&store, &clock).await;
    let logs = CapturedLogs::new();
    let (recorded, tier) = counted_tier(limit(30, 2), GcraFallback::Local);
    let limiter: TierLimiter<IpAddr, DefaultClock> =
        logs.capture(|| TierLimiter::new(&gcra, tier, DefaultClock::default()));
    let ready = ready_events(&logs);
    assert_eq!(ready.len(), 1);
    assert_eq!(ready[0].level, Level::Info);
    assert_eq!(ready[0].field("scope"), Some("shared"));
    assert_eq!(ready[0].field("backend"), Some("shared_stand_in"));
    assert_eq!(ready[0].field("fallback"), Some("local"));

    let key = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 9));
    assert!(limiter.check(&key).await.is_ok());
    assert!(limiter.check(&key).await.is_ok());
    clock.advance(chrono::TimeDelta::milliseconds(500));
    // The bucket is full until 30 s after the first attempt: 29.5 s, rounded up.
    let rejection = limiter.check(&key).await.unwrap_err();
    assert_eq!(rejection.retry_after_seconds(), 30);
    assert_eq!(rejection.reason(), RateLimitRejectionReason::QuotaExhausted);
    clock.advance(chrono::TimeDelta::milliseconds(29_499));
    assert!(limiter.check(&key).await.is_err(), "one millisecond early");
    clock.advance(chrono::TimeDelta::milliseconds(1));
    assert!(limiter.check(&key).await.is_ok(), "exactly one period");
    assert!(limiter.check(&key).await.is_err());
    // Another key has its own bucket.
    assert!(
        limiter
            .check(&IpAddr::V4(Ipv4Addr::new(203, 0, 113, 10)))
            .await
            .is_ok()
    );
    // Exactly one acquisition per request: no local pre-check, no second round trip.
    assert_eq!(store.buckets.lock().unwrap().len(), 7);
    assert_eq!(
        recorded.take(),
        [
            (RateLimitOutcome::Admitted, RateLimitSource::Shared),
            (RateLimitOutcome::Admitted, RateLimitSource::Shared),
            (RateLimitOutcome::Limited, RateLimitSource::Shared),
            (RateLimitOutcome::Limited, RateLimitSource::Shared),
            (RateLimitOutcome::Admitted, RateLimitSource::Shared),
            (RateLimitOutcome::Limited, RateLimitSource::Shared),
            (RateLimitOutcome::Admitted, RateLimitSource::Shared),
        ]
    );
    // Retaining is an in-process concern; the shared cache expires its own buckets.
    limiter.retain_recent();
}

/// Two instances on one shared store enforce one limit: a concurrent burst over both admits
/// exactly `burst` in total.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_instances_on_a_shared_store_admit_exactly_one_burst() {
    let shared = Arc::new(MemoryCache::new(60, CacheMetrics::disabled()));
    let clock = manual_clock();
    let mut instances = Vec::new();
    for _ in 0..2 {
        let store = SharedStore::instance(&shared);
        let gcra = shared_limiter(&store, &clock).await;
        let limiter: TierLimiter<String, DefaultClock> =
            TierLimiter::new(&gcra, tier(limit(60, 5)), DefaultClock::default());
        instances.push(Arc::new(limiter));
    }
    let barrier = Arc::new(tokio::sync::Barrier::new(40));
    let mut jobs = Vec::new();
    for attempt in 0..40 {
        let limiter = Arc::clone(&instances[attempt % 2]);
        let barrier = Arc::clone(&barrier);
        jobs.push(tokio::spawn(async move {
            barrier.wait().await;
            limiter.check(&"one-client".to_owned()).await.is_ok()
        }));
    }
    let mut admitted = 0;
    for job in jobs {
        admitted += usize::from(job.await.unwrap());
    }
    assert_eq!(admitted, 5);
}

/// While the shared store is unavailable, a `Local` tier decides with this instance's bucket:
/// one WARN when the run starts, DEBUG while it lasts, one INFO when the shared store decides
/// again, and each fallback decision counted as `local_fallback`.
#[tokio::test]
async fn a_local_tier_degrades_to_its_local_bucket_and_recovers() {
    let shared = Arc::new(MemoryCache::new(60, CacheMetrics::disabled()));
    let store = SharedStore::instance(&shared);
    let clock = manual_clock();
    let gcra = shared_limiter(&store, &clock).await;
    let (recorded, tier) = counted_tier(limit(60, 2), GcraFallback::Local);
    let limiter: TierLimiter<String, DefaultClock> =
        TierLimiter::new(&gcra, tier, DefaultClock::default());
    let key = "client".to_owned();
    let logs = CapturedLogs::new();

    // The shared bucket has one attempt left when the store goes down.
    assert!(logs.capture_future(limiter.check(&key)).await.is_ok());
    store.set(StoreState::Down);
    // The local bucket starts full: two attempts, then limited.
    assert!(logs.capture_future(limiter.check(&key)).await.is_ok());
    assert!(logs.capture_future(limiter.check(&key)).await.is_ok());
    assert_eq!(
        logs.capture_future(limiter.check(&key))
            .await
            .unwrap_err()
            .retry_after_seconds(),
        60
    );
    store.set(StoreState::Up);
    assert!(logs.capture_future(limiter.check(&key)).await.is_ok());
    assert!(logs.capture_future(limiter.check(&key)).await.is_err());

    let tier_events: Vec<_> = logs
        .events()
        .into_iter()
        .filter(|event| event.field("rate_limit_tier").is_some())
        .map(|event| (event.level, event.message))
        .collect();
    assert_eq!(
        tier_events,
        [
            (
                Level::Warn,
                "shared rate limit store unavailable; the tier decides with this instance's \
                 local bucket"
                    .to_owned()
            ),
            (
                Level::Debug,
                "shared rate limit store still unavailable; deciding locally".to_owned()
            ),
            (
                Level::Debug,
                "shared rate limit store still unavailable; deciding locally".to_owned()
            ),
            (
                Level::Info,
                "rate limit tier decides on the shared store again".to_owned()
            ),
        ]
    );
    assert_eq!(
        recorded.take(),
        [
            (RateLimitOutcome::Admitted, RateLimitSource::Shared),
            (RateLimitOutcome::Admitted, RateLimitSource::LocalFallback),
            (RateLimitOutcome::Admitted, RateLimitSource::LocalFallback),
            (RateLimitOutcome::Limited, RateLimitSource::LocalFallback),
            (RateLimitOutcome::Admitted, RateLimitSource::Shared),
            (RateLimitOutcome::Limited, RateLimitSource::Shared),
        ]
    );
}

/// While the shared store is unavailable, a `Refuse` tier refuses every request with one period
/// as the retry delay, warns once, and decides normally when the store is back.
#[tokio::test]
async fn a_refuse_tier_rejects_while_the_shared_store_is_unavailable() {
    let shared = Arc::new(MemoryCache::new(60, CacheMetrics::disabled()));
    let store = SharedStore::instance(&shared);
    let clock = manual_clock();
    let gcra = shared_limiter(&store, &clock).await;
    let (recorded, tier) = counted_tier(limit(45, 3), GcraFallback::Refuse);
    let limiter: TierLimiter<String, DefaultClock> =
        TierLimiter::new(&gcra, tier, DefaultClock::default());
    let key = "credential".to_owned();
    let logs = CapturedLogs::new();

    store.set(StoreState::Down);
    for _ in 0..3 {
        let rejection = logs.capture_future(limiter.check(&key)).await.unwrap_err();
        assert_eq!(rejection.retry_after_seconds(), 45);
        assert_eq!(rejection.reason(), RateLimitRejectionReason::NoDecision);
    }
    store.set(StoreState::Up);
    assert!(logs.capture_future(limiter.check(&key)).await.is_ok());

    let events = logs.events();
    let warnings: Vec<_> = events
        .iter()
        .filter(|event| event.level == Level::Warn)
        .collect();
    assert_eq!(warnings.len(), 1);
    assert_eq!(
        warnings[0].message,
        "shared rate limit store gave no decision; the tier refuses requests"
    );
    assert_eq!(warnings[0].field("fallback"), Some("refuse"));
    assert_eq!(
        warnings[0].field("error"),
        Some("the shared GCRA store is unavailable")
    );
    let refusals: Vec<_> = events
        .iter()
        .filter(|event| event.message == "rate limit refused the request")
        .collect();
    assert_eq!(refusals.len(), 3);
    assert!(
        refusals
            .iter()
            .all(|event| event.field("reason") == Some("no_decision")
                && event.field("retry_after_ms") == Some("45000"))
    );
    assert!(events.iter().any(|event| event.level == Level::Info
        && event.message == "rate limit tier decides on the shared store again"));
    assert_eq!(
        recorded.take(),
        [
            (RateLimitOutcome::Refused, RateLimitSource::Shared),
            (RateLimitOutcome::Refused, RateLimitSource::Shared),
            (RateLimitOutcome::Refused, RateLimitSource::Shared),
            (RateLimitOutcome::Admitted, RateLimitSource::Shared),
        ]
    );
}

/// A command error is not an outage: even a `Local` tier refuses instead of quietly deciding
/// per instance while the store looks healthy.
#[tokio::test]
async fn a_command_error_refuses_even_on_a_local_tier() {
    let shared = Arc::new(MemoryCache::new(60, CacheMetrics::disabled()));
    let store = SharedStore::instance(&shared);
    let clock = manual_clock();
    let gcra = shared_limiter(&store, &clock).await;
    let (recorded, tier) = counted_tier(limit(10, 5), GcraFallback::Local);
    let limiter: TierLimiter<String, DefaultClock> =
        TierLimiter::new(&gcra, tier, DefaultClock::default());
    store.set(StoreState::Broken);
    let logs = CapturedLogs::new();
    for _ in 0..2 {
        let rejection = logs
            .capture_future(limiter.check(&"client".to_owned()))
            .await
            .unwrap_err();
        assert_eq!(rejection.retry_after_seconds(), 10);
        assert_eq!(rejection.reason(), RateLimitRejectionReason::NoDecision);
    }
    let levels: Vec<_> = logs
        .events()
        .into_iter()
        .filter(|event| event.field("rate_limit_tier").is_some())
        .map(|event| event.level)
        .collect();
    assert_eq!(levels, [Level::Warn, Level::Debug]);
    assert_eq!(
        recorded.take(),
        [
            (RateLimitOutcome::Refused, RateLimitSource::Shared),
            (RateLimitOutcome::Refused, RateLimitSource::Shared),
        ]
    );
}

/// The cache sees the tier id and the SHA-256 of the key's identity, never the key itself.
#[tokio::test]
async fn keys_are_hashed_before_they_reach_the_cache() {
    let shared = Arc::new(MemoryCache::new(60, CacheMetrics::disabled()));
    let store = SharedStore::instance(&shared);
    let clock = manual_clock();
    let gcra = shared_limiter(&store, &clock).await;
    let limiter: TierLimiter<IpAddr, DefaultClock> =
        TierLimiter::new(&gcra, tier(limit(60, 1)), DefaultClock::default());
    let client = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 23));
    let _ = limiter.check(&client).await;
    let buckets = store.buckets.lock().unwrap().clone();
    assert_eq!(
        buckets,
        [format!(
            "{TEST_TIER}/{}",
            aster_forge_crypto::sha256_hex(&[4, 198, 51, 100, 23])
        )]
    );
    assert!(!buckets[0].contains("198.51.100.23"));
    assert_eq!(buckets[0].len(), TEST_TIER.as_str().len() + 1 + 64);
}

/// Key identities are injective across families and equal for equal keys, so the shared mode
/// separates exactly the keys the in-process mode separates.
#[test]
fn key_identities_separate_what_eq_separates() {
    let v4 = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));
    let mapped = IpAddr::V6(Ipv4Addr::new(192, 0, 2, 1).to_ipv6_mapped());
    assert_ne!(v4, mapped);
    assert_ne!(v4.identity(), mapped.identity());
    assert_eq!(v4.identity().as_ref(), [4, 192, 0, 2, 1]);
    let v6 = IpAddr::V6(Ipv6Addr::LOCALHOST);
    let mut expected = vec![6];
    expected.extend_from_slice(&Ipv6Addr::LOCALHOST.octets());
    assert_eq!(v6.identity().as_ref(), expected.as_slice());
    assert_eq!("user".to_owned().identity().as_ref(), b"user");
    // Two tiers never share a bucket for the same key.
    let other = ReverseDns::new("com.astercosm.forge.test.other");
    assert_ne!(shared_bucket(&TEST_TIER, &v4), shared_bucket(&other, &v4));
    assert_eq!(
        shared_bucket(&TEST_TIER, &v4),
        shared_bucket(&TEST_TIER, &v4)
    );
}

/// Disabled metrics record nothing and say so in `Debug`; a tier's accessors return what it was
/// built with.
#[test]
fn a_tier_keeps_its_configuration() {
    let configured = limit(7, 3);
    let tier = RateLimitTier::new(
        TEST_TIER,
        configured,
        GcraFallback::Refuse,
        RateLimitMetrics::disabled(),
    );
    assert_eq!(tier.id(), &TEST_TIER);
    assert_eq!(tier.limit(), configured);
    assert_eq!(tier.fallback(), GcraFallback::Refuse);
    tier.record(RateLimitOutcome::Admitted, RateLimitSource::Process);
    assert!(format!("{tier:?}").contains("RateLimitMetrics { enabled: false }"));
    for (outcome, text) in [
        (RateLimitOutcome::Admitted, "admitted"),
        (RateLimitOutcome::Limited, "limited"),
        (RateLimitOutcome::Refused, "refused"),
    ] {
        assert_eq!(outcome.as_str(), text);
    }
    for (reason, text) in [
        (RateLimitRejectionReason::QuotaExhausted, "quota_exhausted"),
        (RateLimitRejectionReason::NoDecision, "no_decision"),
    ] {
        assert_eq!(reason.as_str(), text);
    }
    for (source, text) in [
        (RateLimitSource::Process, "process"),
        (RateLimitSource::Shared, "shared"),
        (RateLimitSource::LocalFallback, "local_fallback"),
    ] {
        assert_eq!(source.as_str(), text);
    }
}

/// `RateLimitClientMetrics` counts each decision under its tier, outcome and source.
#[cfg(feature = "metrics")]
#[tokio::test]
async fn client_metrics_count_decisions_per_tier_outcome_and_source() {
    use crate::rate_limit::RateLimitClientMetrics;
    let provider = aster_forge_metrics::MetricsProvider::builder()
        .with_prometheus()
        .unwrap()
        .build()
        .unwrap();
    let metrics = RateLimitClientMetrics::new(&provider).unwrap();
    assert!(matches!(
        RateLimitClientMetrics::new(&provider),
        Err(aster_forge_metrics::MetricError::DuplicateRegistration)
    ));
    let tier = RateLimitTier::new(
        TEST_TIER,
        limit(60, 1),
        GcraFallback::Local,
        RateLimitMetrics::new(Arc::new(metrics.clone())),
    );
    for (outcome, source) in [
        (RateLimitOutcome::Admitted, RateLimitSource::Shared),
        (RateLimitOutcome::Admitted, RateLimitSource::Shared),
        (RateLimitOutcome::Limited, RateLimitSource::LocalFallback),
        (RateLimitOutcome::Refused, RateLimitSource::Shared),
    ] {
        tier.record(outcome, source);
    }
    assert!(format!("{metrics:?}").starts_with("RateLimitClientMetrics"));
    let raw = provider
        .export_prometheus(Duration::from_secs(1))
        .await
        .unwrap();
    let sample = |outcome: &str, source: &str| {
        raw.lines()
            .filter(|line| {
                line.starts_with("aster_http_rate_limit_decisions_total{")
                    && line.contains(&format!("tier=\"{TEST_TIER}\""))
                    && line.contains(&format!("outcome=\"{outcome}\""))
                    && line.contains(&format!("source=\"{source}\""))
            })
            .map(|line| line.rsplit_once(' ').unwrap().1.parse::<f64>().unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(sample("admitted", "shared"), [2.0], "{raw}");
    assert_eq!(sample("limited", "local_fallback"), [1.0], "{raw}");
    assert_eq!(sample("refused", "shared"), [1.0], "{raw}");
}

/// The in-process limiter keeps the clock the transport passes, so tier tests stay
/// deterministic without sleeping.
#[test]
fn the_in_process_mode_runs_on_the_injected_clock() {
    let clock = governor::clock::FakeRelativeClock::default();
    let limiter: TierLimiter<String, _> =
        TierLimiter::new(&memory_limiter(), tier(limit(2, 1)), clock.clone());
    let key = "key".to_owned();
    let probe = crate::rate_limit::sweep_probe::SweepProbe::new();
    let check = |key| probe.capture(|| futures::executor::block_on(limiter.check(key)));
    assert!(check(&key).is_ok());
    assert!(check(&key).is_err());
    clock.advance(Duration::from_secs(2));
    assert!(check(&key).is_ok());
    assert_eq!(probe.sweeps(), 1);
}
