//! Framework-neutral rate-limit tiers, governor quotas and normalized keyed rate limiting.
//!
//! Every limiter is built from a
//! [`RateLimitTier`](crate::shared::rate_limit::RateLimitTier) and the product's
//! [`GcraLimiter`](aster_forge_cache::GcraLimiter), and runs in the mode the constructed cache
//! selects: in process with `governor` on a memory cache, or once across the deployment on the
//! cache's GCRA when the cache is shared (Redis).
//!
//! Every in-process keyed limiter cleans up after itself: the request path
//! runs an amortized sweep of expired buckets at most once per sweep interval
//! (see [`sweep_interval`](crate::shared::rate_limit::sweep_interval)), so
//! attacker-controlled keys such as client IPs or usernames cannot grow memory
//! without bound and products do not need a maintenance task. `retain_recent()` stays available for explicit control.
//! A shared cache bounds its buckets itself (each expires once it would be full again).
pub use aster_forge_cache::GcraLimitConfig;
use aster_forge_cache::GcraLimiter;
use governor::clock::{Clock, DefaultClock, QuantaInstant, Reference};
use governor::middleware::NoOpMiddleware;
use governor::state::keyed::DefaultKeyedStateStore;
use governor::{NotUntil, Quota, RateLimiter};
use std::hash::Hash;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

mod metrics;
mod tier;

#[cfg(feature = "metrics")]
pub use metrics::RateLimitClientMetrics;
pub use metrics::{
    RateLimitEvent, RateLimitMetrics, RateLimitMetricsRecorder, RateLimitOutcome, RateLimitSource,
};
pub(crate) use tier::TierLimiter;
#[cfg(test)]
pub(crate) use tier::tests::{memory_limiter, tier as test_tier};
pub use tier::{RateLimitKey, RateLimitTier};

/// Lower bound for the automatic sweep interval.
///
/// Quotas built from whole seconds never go below it; it only stops a
/// sub-second quota from scanning the whole key map on every request.
pub const MIN_SWEEP_INTERVAL: Duration = Duration::from_secs(1);

/// Returns how often a limiter built from `quota` sweeps its expired buckets.
///
/// The interval is the quota's replenish period (one cell), floored at
/// [`MIN_SWEEP_INTERVAL`]. Governor drops a bucket once it has been idle for
/// one period past its theoretical arrival time, so a key used once becomes
/// removable two periods after that request and a key that spent its whole
/// burst `burst + 1` periods after its last request. A bucket is therefore
/// retained at most until that expiry plus one sweep interval: for quotas of
/// one second or longer the map holds roughly the single-use keys seen in the
/// last two or three periods, while for sub-second quotas the one-second floor
/// dominates and the map holds the keys seen in about the last second. Each
/// sweep visits every tracked key once, so in steady state the amortized cost
/// stays a few entries per request.
#[must_use]
pub fn sweep_interval(quota: Quota) -> Duration {
    quota.replenish_interval().max(MIN_SWEEP_INTERVAL)
}

/// Governor keyed limiter that sweeps its own expired buckets on the check path.
///
/// The last sweep time lives in an atomic as nanoseconds since construction on
/// the limiter's own clock. When a check observes that at least the sweep
/// interval has passed, callers race a compare-exchange and only the winner
/// runs [`RateLimiter::retain_recent`]; everyone else proceeds without waiting.
/// No runtime, thread or task is involved.
///
/// There is no hard cap on tracked keys. Governor's `DashMap` store has no
/// capacity or eviction API, counting keys means taking every shard lock on
/// every request, and choosing what an over-capacity limiter does (admit new
/// keys untracked, which lets a key rotator bypass the limit, or reject them,
/// which locks out legitimate new clients) is a product availability decision.
/// The sweep already bounds the map by the distinct keys seen within a few
/// quota periods, which is proportional to the request rate the server accepts.
pub(crate) struct SweepingKeyedLimiter<K: Hash + Eq + Clone, C: Clock = DefaultClock> {
    limiter: RateLimiter<K, DefaultKeyedStateStore<K>, C, NoOpMiddleware<C::Instant>>,
    origin: C::Instant,
    sweep_interval_nanos: u64,
    last_sweep_nanos: AtomicU64,
    #[cfg(test)]
    sweeps: AtomicU64,
}

impl<K: Hash + Eq + Clone, C: Clock> SweepingKeyedLimiter<K, C> {
    pub(crate) fn new(quota: Quota, clock: C) -> Self {
        let origin = clock.now();
        Self {
            sweep_interval_nanos: duration_nanos(sweep_interval(quota)),
            limiter: RateLimiter::new(quota, DefaultKeyedStateStore::default(), clock),
            origin,
            last_sweep_nanos: AtomicU64::new(0),
            #[cfg(test)]
            sweeps: AtomicU64::new(0),
        }
    }

    /// Checks one cell for `key`, sweeping expired buckets first when the interval has passed.
    ///
    /// A refusal is logged at DEBUG with the wait, never the key: keys are client IPs and
    /// product identifiers.
    pub(crate) fn check(&self, key: &K) -> Result<(), RateLimitRejection> {
        self.sweep_if_due();
        self.limiter.check_key(key).map_err(|not_until| {
            tier::refuse(
                RateLimitRejectionReason::QuotaExhausted,
                not_until.wait_time_from(self.limiter.clock().now()),
            )
        })
    }

    /// Removes expired buckets now, independent of the automatic sweep schedule.
    pub(crate) fn retain_recent(&self) {
        self.limiter.retain_recent();
    }

    fn sweep_if_due(&self) {
        let now = self
            .limiter
            .clock()
            .now()
            .duration_since(self.origin)
            .as_u64();
        let last = self.last_sweep_nanos.load(Ordering::Acquire);
        if now.saturating_sub(last) < self.sweep_interval_nanos {
            return;
        }
        // The stored time only moves forward: a stale caller either reloads the
        // winner's time (and sees the interval has not passed) or loses the race.
        if self
            .last_sweep_nanos
            .compare_exchange(last, now, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            self.limiter.retain_recent();
            #[cfg(test)]
            self.sweeps.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[cfg(test)]
    pub(crate) fn tracked_keys(&self) -> usize {
        self.limiter.len()
    }

    #[cfg(test)]
    pub(crate) fn sweeps(&self) -> u64 {
        self.sweeps.load(Ordering::Relaxed)
    }
}

fn duration_nanos(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

/// Returns the retry delay in whole seconds for a governor rejection.
///
/// Sub-second waits round up to one second so clients never see a zero delay
/// that invites an immediate retry.
#[must_use]
pub fn retry_after_seconds(not_until: &NotUntil<QuantaInstant>) -> u64 {
    retry_after_on_clock(not_until, &DefaultClock::default())
}

fn retry_after_on_clock<C: Clock>(not_until: &NotUntil<C::Instant>, clock: &C) -> u64 {
    ceil_retry_after(not_until.wait_time_from(clock.now()))
}

fn ceil_retry_after(delay: Duration) -> u64 {
    delay
        .as_secs()
        .saturating_add(u64::from(delay.subsec_nanos() > 0))
        .max(1)
}

/// A keyed string rate limiter with product-neutral key normalization.
///
/// The limiter trims surrounding whitespace and lowercases keys before checking
/// the quota. This suits usernames, email addresses, provider IDs, and similar
/// business-unique identifiers where accidental case differences should not
/// bypass a rate limit. Clones share the same buckets, and expired buckets are
/// swept automatically on the check path.
pub struct NormalizedStringRateLimiter<C: Clock = DefaultClock> {
    enabled: bool,
    limiter: Arc<TierLimiter<String, C>>,
}

impl<C: Clock> Clone for NormalizedStringRateLimiter<C> {
    fn clone(&self) -> Self {
        Self {
            enabled: self.enabled,
            limiter: Arc::clone(&self.limiter),
        }
    }
}

impl NormalizedStringRateLimiter<DefaultClock> {
    /// Builds the limiter of `tier` on the product's GCRA `limiter`, in the mode its cache
    /// selects (see [`RateLimitTier`]), with an enabled flag.
    #[must_use]
    pub fn new(enabled: bool, limiter: &GcraLimiter, tier: RateLimitTier) -> Self {
        Self::with_clock(enabled, limiter, tier, DefaultClock::default())
    }
}

impl<C: Clock> NormalizedStringRateLimiter<C> {
    /// Builds the limiter with the in-process mode on an explicitly supplied clock, for
    /// deterministic tests or products with a deliberate custom clock source.
    #[must_use]
    pub fn with_clock(enabled: bool, limiter: &GcraLimiter, tier: RateLimitTier, clock: C) -> Self {
        Self {
            enabled,
            limiter: Arc::new(TierLimiter::new(limiter, tier, clock)),
        }
    }

    /// Whether checks are enabled. Disabled transport adapters bypass key extraction too.
    #[must_use]
    pub const fn enabled(&self) -> bool {
        self.enabled
    }

    /// Removes expired buckets immediately.
    ///
    /// Products do not need to call this: checks already sweep expired buckets
    /// once per [`sweep_interval`]. It remains for explicit control, such as
    /// trimming memory after a known burst of one-off keys.
    pub fn retain_recent(&self) {
        self.limiter.retain_recent();
    }

    /// Checks a raw key after trimming whitespace and lowercasing it: `Some` with the retry
    /// delay when the request must be refused.
    pub async fn check(&self, raw_key: &str) -> Option<RateLimitRejection> {
        if !self.enabled {
            return None;
        }

        let key = raw_key.trim().to_ascii_lowercase();
        self.limiter.check(&key).await.err()
    }

    #[cfg(test)]
    pub(crate) fn sweeping(&self) -> &SweepingKeyedLimiter<String, C> {
        self.limiter.process_for_tests()
    }
}

/// Why a transport refused a request before any quota check, for its DEBUG event.
#[cfg(any(feature = "actix", feature = "axum"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RateLimitRefusal {
    /// The product's key extraction refused the request before any quota check.
    KeyUnavailable,
}

#[cfg(any(feature = "actix", feature = "axum"))]
impl RateLimitRefusal {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::KeyUnavailable => "key_unavailable",
        }
    }
}

/// Why a tier refused a request, so a product can tell a spent quota from a missing decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateLimitRejectionReason {
    /// The key's quota is spent until the retry delay passes.
    QuotaExhausted,
    /// The shared store gave no quota decision (see [`RateLimitOutcome::Refused`]): it was
    /// unavailable under [`GcraFallback::Refuse`](aster_forge_cache::GcraFallback::Refuse), it
    /// answered with an error, or the local fallback's bucket map was full. The retry delay is
    /// one period. A product that wants a 5xx instead of the 429 maps this reason.
    NoDecision,
}

impl RateLimitRejectionReason {
    /// The reason as a static `snake_case` string, for the `reason` log field.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::QuotaExhausted => "quota_exhausted",
            Self::NoDecision => "no_decision",
        }
    }
}

/// Product-neutral rate-limit rejection metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateLimitRejection {
    retry_after_seconds: u64,
    reason: RateLimitRejectionReason,
}

impl RateLimitRejection {
    const fn new(retry_after_seconds: u64, reason: RateLimitRejectionReason) -> Self {
        Self {
            retry_after_seconds,
            reason,
        }
    }

    /// Returns how many seconds clients should wait before retrying.
    #[must_use]
    pub const fn retry_after_seconds(self) -> u64 {
        self.retry_after_seconds
    }

    /// Why the request was refused.
    #[must_use]
    pub const fn reason(self) -> RateLimitRejectionReason {
        self.reason
    }
}

/// Builds a governor quota from a configured limit: a burst of `burst_size`, then one more
/// every `seconds_per_request`. The same [`GcraLimitConfig`] drives the cache's shared GCRA
/// limits, so a product configures each tier once.
///
/// # Panics
/// Panics only if governor rejects a non-zero period.
#[expect(clippy::expect_used, reason = "NonZeroU64 creates a non-zero duration")]
#[must_use]
pub fn rate_limit_quota(limit: GcraLimitConfig) -> Quota {
    Quota::with_period(Duration::from_secs(limit.seconds_per_request().get()))
        .expect("non-zero period")
        .allow_burst(limit.burst_size())
}

#[cfg(test)]
mod tests {
    use super::*;
    use governor::clock::FakeRelativeClock;
    use std::num::{NonZeroU32, NonZeroU64};
    #[test]
    fn quota_refills_at_the_exact_boundary_without_sleep() {
        let clock = FakeRelativeClock::default();
        let quota = rate_limit_quota(
            crate::shared::rate_limit::GcraLimitConfig::new(
                NonZeroU64::new(2).unwrap(),
                NonZeroU32::new(2).unwrap(),
            )
            .unwrap(),
        );
        let limiter = RateLimiter::dashmap_with_clock(quota, clock.clone());
        assert!(limiter.check_key(&"one").is_ok());
        assert!(limiter.check_key(&"one").is_ok());
        assert!(limiter.check_key(&"one").is_err());
        assert!(limiter.check_key(&"two").is_ok());
        clock.advance(Duration::from_millis(1999));
        assert!(limiter.check_key(&"one").is_err());
        clock.advance(Duration::from_millis(1));
        assert!(limiter.check_key(&"one").is_ok());
        assert!(limiter.check_key(&"one").is_err());
    }

    /// One configured limit, two limiters: governor (in-process) and the cache's GCRA (shared)
    /// admit and refuse the same attempts at the same times, so a product's tier means the
    /// same thing wherever it is enforced.
    #[tokio::test]
    async fn governor_and_the_cache_gcra_agree_on_one_configured_limit() {
        use aster_forge_cache::{
            CacheBackend, GcraFallback, GcraLimiter, MemoryCache, RedisEvictionPolicy,
        };
        use aster_forge_utils::time::ManualClock;
        let limit: GcraLimitConfig =
            serde_json::from_str(r#"{"seconds_per_request": 3, "burst_size": 2}"#).unwrap();
        let fake = FakeRelativeClock::default();
        let governor = RateLimiter::dashmap_with_clock(rate_limit_quota(limit), fake.clone());
        let manual =
            ManualClock::new(chrono::DateTime::from_timestamp_millis(1_800_000_000_000).unwrap());
        let cache: std::sync::Arc<dyn CacheBackend> = std::sync::Arc::new(MemoryCache::new(
            60,
            aster_forge_cache::CacheMetrics::disabled(),
        ));
        let gcra = GcraLimiter::new(
            cache,
            RedisEvictionPolicy::RequireNoEviction,
            std::sync::Arc::new(manual.clone()),
        )
        .await
        .unwrap();
        // Elapsed milliseconds before each attempt: the burst, the boundary of one period, and a
        // long pause that refills the whole burst.
        for step in [0, 0, 0, 2_999, 1, 0, 2_999, 1, 30_000, 0, 0, 0] {
            fake.advance(Duration::from_millis(step));
            manual.advance(chrono::TimeDelta::milliseconds(
                i64::try_from(step).unwrap(),
            ));
            let by_governor = governor.check_key(&"key").is_ok();
            let by_gcra = gcra
                .acquire("key", limit, GcraFallback::Refuse)
                .await
                .unwrap()
                .is_allowed();
            assert_eq!(by_governor, by_gcra, "after +{step} ms");
        }
    }

    #[test]
    fn multi_second_retry_delay_rounds_up_instead_of_inviting_early_retry() {
        assert_eq!(ceil_retry_after(Duration::from_millis(1999)), 2);
        assert_eq!(ceil_retry_after(Duration::from_millis(59_999)), 60);
        assert_eq!(ceil_retry_after(Duration::from_secs(2)), 2);
        assert_eq!(ceil_retry_after(Duration::ZERO), 1);
    }
    #[test]
    fn retry_after_seconds_rounds_sub_second_waits_up_to_one() {
        let quota = governor::Quota::with_period(std::time::Duration::from_secs(1))
            .unwrap()
            .allow_burst(NonZeroU32::new(1).unwrap());
        let limiter = governor::RateLimiter::keyed(quota);

        assert!(limiter.check_key(&"key").is_ok());
        let not_until = limiter
            .check_key(&"key")
            .expect_err("second immediate check should be rate limited");

        // The remaining wait is strictly below one second (some nanoseconds have
        // elapsed since the first check), so truncating whole seconds would
        // report 0 and tell the client to retry immediately.
        assert_eq!(retry_after_seconds(&not_until), 1);
    }
    #[tokio::test]
    async fn normalized_string_limiter_can_be_disabled() {
        let limiter = NormalizedStringRateLimiter::new(
            false,
            &memory_limiter(),
            test_tier(
                crate::shared::rate_limit::GcraLimitConfig::new(
                    NonZeroU64::new(60).unwrap(),
                    NonZeroU32::new(1).unwrap(),
                )
                .unwrap(),
            ),
        );

        assert!(limiter.check("admin@example.com").await.is_none());
        assert!(limiter.check("admin@example.com").await.is_none());
    }
    fn fake_limiter(
        seconds_per_request: u64,
        burst: u32,
    ) -> (
        FakeRelativeClock,
        SweepingKeyedLimiter<u32, FakeRelativeClock>,
    ) {
        let clock = FakeRelativeClock::default();
        let quota = rate_limit_quota(
            crate::shared::rate_limit::GcraLimitConfig::new(
                NonZeroU64::new(seconds_per_request).unwrap(),
                NonZeroU32::new(burst).unwrap(),
            )
            .unwrap(),
        );
        (clock.clone(), SweepingKeyedLimiter::new(quota, clock))
    }

    #[test]
    fn sweep_interval_is_the_replenish_period_floored_at_one_second() {
        let per_minute = rate_limit_quota(
            crate::shared::rate_limit::GcraLimitConfig::new(
                NonZeroU64::new(60).unwrap(),
                NonZeroU32::new(5).unwrap(),
            )
            .unwrap(),
        );
        assert_eq!(sweep_interval(per_minute), Duration::from_mins(1));
        let per_second = rate_limit_quota(
            crate::shared::rate_limit::GcraLimitConfig::new(
                NonZeroU64::new(1).unwrap(),
                NonZeroU32::new(1).unwrap(),
            )
            .unwrap(),
        );
        assert_eq!(sweep_interval(per_second), MIN_SWEEP_INTERVAL);
        let sub_second = Quota::with_period(Duration::from_millis(10)).unwrap();
        assert_eq!(sweep_interval(sub_second), MIN_SWEEP_INTERVAL);
    }

    #[test]
    fn expired_buckets_disappear_after_the_interval_without_a_product_call() {
        let (clock, limiter) = fake_limiter(2, 1);
        assert!(limiter.check(&1).is_ok());
        assert_eq!(limiter.tracked_keys(), 1);

        // A single-use key becomes removable two periods after its request; the
        // first sweep (one period in) must keep it because it is still limited.
        clock.advance(Duration::from_secs(2));
        assert!(limiter.check(&2).is_ok());
        assert_eq!(limiter.sweeps(), 1);
        assert_eq!(limiter.tracked_keys(), 2);

        clock.advance(Duration::from_secs(2));
        assert!(limiter.check(&3).is_ok());
        assert_eq!(limiter.sweeps(), 2);
        assert_eq!(
            limiter.tracked_keys(),
            2,
            "key 1 is swept, key 2 is still within its window, key 3 is new"
        );
    }

    #[test]
    fn sweep_runs_exactly_at_the_interval_and_not_one_nanosecond_before() {
        let (clock, limiter) = fake_limiter(10, 1);
        let interval = Duration::from_secs(10);
        let tick = Duration::from_nanos(1);

        clock.advance(interval.saturating_sub(tick));
        assert!(limiter.check(&1).is_ok());
        assert_eq!(limiter.sweeps(), 0, "interval minus 1ns must not sweep");

        clock.advance(tick);
        assert!(limiter.check(&2).is_ok());
        assert_eq!(limiter.sweeps(), 1, "exactly the interval must sweep");
        assert!(limiter.check(&3).is_ok());
        assert_eq!(limiter.sweeps(), 1, "the same instant never sweeps twice");

        // The next interval is measured from the last sweep, not from construction.
        clock.advance(interval.saturating_sub(tick));
        assert!(limiter.check(&4).is_ok());
        assert_eq!(limiter.sweeps(), 1);
        clock.advance(tick);
        assert!(limiter.check(&5).is_ok());
        assert_eq!(limiter.sweeps(), 2);
    }

    #[test]
    fn sweep_removes_a_bucket_exactly_at_its_expiry_and_keeps_one_a_nanosecond_younger() {
        // Period 2s: a key used once at t becomes removable at t + 4s. Sweeps
        // run at 2s and 4s, so the second sweep lands exactly on key 1's expiry.
        let (clock, limiter) = fake_limiter(2, 1);
        assert!(limiter.check(&1).is_ok());
        clock.advance(Duration::from_nanos(1));
        assert!(limiter.check(&2).is_ok());

        clock.advance(Duration::from_secs(2).saturating_sub(Duration::from_nanos(1)));
        assert!(limiter.check(&3).is_ok());
        assert_eq!(limiter.sweeps(), 1);
        assert_eq!(
            limiter.tracked_keys(),
            3,
            "nothing is expired at the first sweep"
        );

        clock.advance(Duration::from_secs(2));
        assert!(limiter.check(&4).is_ok());
        assert_eq!(limiter.sweeps(), 2);
        // Key 1 expires exactly now and is gone; key 2 expires 1ns later and
        // stays; keys 3 and 4 are live. Re-checking a tracked key does not grow
        // the map, re-checking a swept one does.
        assert_eq!(limiter.tracked_keys(), 3);
        assert!(limiter.check(&2).is_ok());
        assert_eq!(limiter.tracked_keys(), 3, "key 2 survived the sweep");
        assert!(limiter.check(&1).is_ok());
        assert_eq!(limiter.tracked_keys(), 4, "key 1 had been swept");
    }

    #[test]
    fn a_swept_key_that_returns_starts_with_a_full_burst() {
        let (clock, limiter) = fake_limiter(10, 3);
        for _ in 0..3 {
            assert!(limiter.check(&1).is_ok());
        }
        assert!(limiter.check(&1).is_err());
        // Burst of 3 exhausted at t=0: removable at (3 + 1) periods.
        clock.advance(Duration::from_secs(40));
        assert!(limiter.check(&2).is_ok());
        assert_eq!(limiter.sweeps(), 1);
        assert_eq!(limiter.tracked_keys(), 1, "key 1 was swept");

        for _ in 0..3 {
            assert!(
                limiter.check(&1).is_ok(),
                "a fresh bucket allows the whole burst"
            );
        }
        let rejection = limiter.check(&1).unwrap_err();
        assert_eq!(rejection.retry_after_seconds(), 10);
        assert_eq!(limiter.tracked_keys(), 2);
    }

    #[test]
    fn live_buckets_stay_limited_for_checks_racing_the_sweep() {
        let (clock, limiter) = fake_limiter(60, 2);
        // An exhausted live key plus many idle keys that the sweep removes.
        assert!(limiter.check(&0).is_ok());
        assert!(limiter.check(&0).is_ok());
        for key in 1..=5_000 {
            assert!(limiter.check(&key).is_ok());
        }
        // 120s later the idle keys are removable; key 0 has refilled exactly
        // two cells, so it may pass twice in total across all threads.
        clock.advance(Duration::from_mins(2));
        let threads = 8;
        let allowed = std::sync::atomic::AtomicU32::new(0);
        let barrier = std::sync::Barrier::new(threads);
        std::thread::scope(|scope| {
            for _ in 0..threads {
                scope.spawn(|| {
                    barrier.wait();
                    for _ in 0..50 {
                        if limiter.check(&0).is_ok() {
                            allowed.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                });
            }
        });
        assert_eq!(limiter.sweeps(), 1);
        assert_eq!(
            allowed.load(Ordering::Relaxed),
            2,
            "the sweep never resets live quota"
        );
        assert_eq!(limiter.tracked_keys(), 1);
    }

    #[test]
    fn rejected_checks_still_drive_the_sweep() {
        let (clock, limiter) = fake_limiter(1, 1);
        assert!(limiter.check(&1).is_ok());
        clock.advance(Duration::from_millis(1500));
        assert!(limiter.check(&2).is_ok());
        assert!(limiter.check(&2).is_err());
        clock.advance(Duration::from_secs(1));
        // Only the already-tracked key 2 arrives after the interval; its check
        // still sweeps the idle key 1.
        assert!(limiter.check(&2).is_ok());
        assert!(limiter.check(&2).is_err());
        assert_eq!(limiter.sweeps(), 2);
        assert_eq!(limiter.tracked_keys(), 1);
    }

    #[test]
    fn unexpired_buckets_keep_their_counts_across_a_sweep() {
        let (clock, limiter) = fake_limiter(10, 3);
        for _ in 0..3 {
            assert!(limiter.check(&1).is_ok());
        }
        assert!(limiter.check(&1).is_err());

        clock.advance(Duration::from_secs(10));
        assert!(limiter.check(&2).is_ok());
        assert_eq!(limiter.sweeps(), 1);
        assert_eq!(limiter.tracked_keys(), 2);
        // One period replenished exactly one cell; a fresh bucket would allow three.
        assert!(limiter.check(&1).is_ok());
        let rejection = limiter.check(&1).unwrap_err();
        assert_eq!(rejection.retry_after_seconds(), 10);
    }

    #[test]
    fn explicit_retain_recent_still_works_and_keeps_live_buckets() {
        let (clock, limiter) = fake_limiter(1, 1);
        assert!(limiter.check(&1).is_ok());
        assert!(limiter.check(&2).is_ok());
        assert!(limiter.check(&2).is_err());
        clock.advance(Duration::from_millis(500));
        limiter.retain_recent();
        assert_eq!(limiter.tracked_keys(), 2);
        assert!(
            limiter.check(&2).is_err(),
            "explicit sweep keeps the exhausted bucket"
        );
        clock.advance(Duration::from_millis(1500));
        limiter.retain_recent();
        assert_eq!(limiter.tracked_keys(), 0);
    }

    #[test]
    fn concurrent_checks_run_at_most_one_sweep_per_interval() {
        let (clock, limiter) = fake_limiter(5, 1);
        let threads = 8;
        let checks_per_thread = 200;
        for round in 1..=4_u32 {
            clock.advance(Duration::from_secs(5));
            let barrier = std::sync::Barrier::new(threads);
            std::thread::scope(|scope| {
                for thread in 0..threads {
                    let limiter = &limiter;
                    let barrier = &barrier;
                    scope.spawn(move || {
                        barrier.wait();
                        for check in 0..checks_per_thread {
                            let key = u32::try_from(thread * checks_per_thread + check).unwrap();
                            let _ = limiter.check(&(round * 100_000 + key));
                        }
                    });
                }
            });
            assert_eq!(limiter.sweeps(), u64::from(round));
        }
    }

    #[test]
    fn tracked_keys_stay_bounded_while_distinct_keys_arrive_across_intervals() {
        let (clock, limiter) = fake_limiter(1, 1);
        let per_interval = 1_000_u32;
        let intervals = 50_u32;
        let mut peak = 0;
        for interval in 0..intervals {
            for key in 0..per_interval {
                assert!(limiter.check(&(interval * per_interval + key)).is_ok());
            }
            peak = peak.max(limiter.tracked_keys());
            clock.advance(Duration::from_secs(1));
        }
        // Keys from the current and the previous interval are still limited;
        // everything older is swept. Without the sweep this would be 50 000.
        assert_eq!(peak, 2 * per_interval as usize);
        assert_eq!(limiter.sweeps(), u64::from(intervals - 1));
    }

    #[tokio::test]
    async fn normalized_limiter_sweeps_expired_keys_on_its_check_path() {
        let clock = FakeRelativeClock::default();
        let limiter = NormalizedStringRateLimiter::with_clock(
            true,
            &memory_limiter(),
            test_tier(
                crate::shared::rate_limit::GcraLimitConfig::new(
                    NonZeroU64::new(60).unwrap(),
                    NonZeroU32::new(1).unwrap(),
                )
                .unwrap(),
            ),
            clock.clone(),
        );
        for user in 0..100 {
            assert!(
                limiter
                    .check(&format!("User{user}@example.com"))
                    .await
                    .is_none()
            );
        }
        assert_eq!(limiter.sweeping().tracked_keys(), 100);
        clock.advance(Duration::from_mins(2));
        assert!(limiter.check(" Fresh@Example.com ").await.is_none());
        assert_eq!(limiter.sweeping().sweeps(), 1);
        assert_eq!(limiter.sweeping().tracked_keys(), 1);
        assert!(limiter.check("fresh@example.com").await.is_some());
    }

    #[tokio::test]
    async fn normalized_limiter_retain_recent_removes_expired_keys_on_demand() {
        let clock = FakeRelativeClock::default();
        let limiter = NormalizedStringRateLimiter::with_clock(
            true,
            &memory_limiter(),
            test_tier(
                crate::shared::rate_limit::GcraLimitConfig::new(
                    NonZeroU64::new(60).unwrap(),
                    NonZeroU32::new(1).unwrap(),
                )
                .unwrap(),
            ),
            clock.clone(),
        );
        assert!(limiter.check("old").await.is_none());
        clock.advance(Duration::from_secs(90));
        assert!(limiter.check("live").await.is_none());
        // 90s is below old's 120s expiry; a product sweep keeps both.
        limiter.retain_recent();
        assert_eq!(limiter.sweeping().tracked_keys(), 2);
        clock.advance(Duration::from_secs(30));
        limiter.retain_recent();
        assert_eq!(limiter.sweeping().tracked_keys(), 1);
        assert!(
            limiter.check("live").await.is_some(),
            "the live key keeps its count"
        );
    }

    #[tokio::test]
    async fn disabled_normalized_limiter_tracks_nothing() {
        let limiter = NormalizedStringRateLimiter::new(
            false,
            &memory_limiter(),
            test_tier(
                crate::shared::rate_limit::GcraLimitConfig::new(
                    NonZeroU64::new(1).unwrap(),
                    NonZeroU32::new(1).unwrap(),
                )
                .unwrap(),
            ),
        );
        for user in 0..10 {
            assert!(limiter.check(&format!("user{user}")).await.is_none());
        }
        assert_eq!(limiter.sweeping().tracked_keys(), 0);
    }

    #[tokio::test]
    async fn normalized_string_limiter_trims_and_lowercases_keys() {
        let limiter = NormalizedStringRateLimiter::new(
            true,
            &memory_limiter(),
            test_tier(
                crate::shared::rate_limit::GcraLimitConfig::new(
                    NonZeroU64::new(60).unwrap(),
                    NonZeroU32::new(1).unwrap(),
                )
                .unwrap(),
            ),
        );

        assert!(limiter.check("Admin@Example.com").await.is_none());
        assert!(limiter.check("other@example.com").await.is_none());
        assert!(limiter.check(" admin@example.com ").await.is_some());
    }
}
