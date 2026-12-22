#![expect(
    clippy::let_underscore_must_use,
    reason = "test code: a panic fails the test"
)]
use super::fixtures::{memory_limiter, tier as test_tier};
use super::*;
use crate::rate_limit::sweep_probe::SweepProbe;
use governor::clock::FakeRelativeClock;
use std::num::{NonZeroU32, NonZeroU64};
#[test]
fn quota_refills_at_the_exact_boundary_without_sleep() {
    let clock = FakeRelativeClock::default();
    let quota = rate_limit_quota(
        aster_forge_cache::GcraLimitConfig::new(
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
        crate::rate_limit::RateLimitEnforcement::Disabled,
        &memory_limiter(),
        test_tier(
            aster_forge_cache::GcraLimitConfig::new(
                NonZeroU64::new(60).unwrap(),
                NonZeroU32::new(1).unwrap(),
            )
            .unwrap(),
        ),
    );

    assert!(limiter.check("admin@example.com").await.is_none());
    assert!(limiter.check("admin@example.com").await.is_none());
}
/// A limiter whose sweeps are read from their events.
struct Probed {
    limiter: SweepingKeyedLimiter<u32, FakeRelativeClock>,
    probe: SweepProbe,
}

impl Probed {
    fn check(&self, key: u32) -> Result<(), RateLimitRejection> {
        self.probe.capture(|| self.limiter.check(&key))
    }

    fn sweeps(&self) -> u64 {
        self.probe.sweeps()
    }

    /// The keys the last automatic sweep kept.
    fn tracked_keys(&self) -> usize {
        self.probe.tracked_keys()
    }

    /// The keys an explicit sweep keeps (it sweeps first).
    fn retained_keys(&self) -> usize {
        self.probe.retained_keys(|| self.limiter.retain_recent())
    }
}

fn fake_limiter(seconds_per_request: u64, burst: u32) -> (FakeRelativeClock, Probed) {
    let clock = FakeRelativeClock::default();
    let quota = rate_limit_quota(
        aster_forge_cache::GcraLimitConfig::new(
            NonZeroU64::new(seconds_per_request).unwrap(),
            NonZeroU32::new(burst).unwrap(),
        )
        .unwrap(),
    );
    (
        clock.clone(),
        Probed {
            limiter: SweepingKeyedLimiter::new(quota, clock),
            probe: SweepProbe::new(),
        },
    )
}

#[test]
fn sweep_interval_is_the_replenish_period_floored_at_one_second() {
    let per_minute = rate_limit_quota(
        aster_forge_cache::GcraLimitConfig::new(
            NonZeroU64::new(60).unwrap(),
            NonZeroU32::new(5).unwrap(),
        )
        .unwrap(),
    );
    assert_eq!(sweep_interval(per_minute), Duration::from_mins(1));
    let per_second = rate_limit_quota(
        aster_forge_cache::GcraLimitConfig::new(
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
    assert!(limiter.check(1).is_ok());

    // A single-use key becomes removable two periods after its request; the
    // first sweep (one period in) must keep it because it is still limited.
    // A sweep runs before its check, so the checked key is not counted yet.
    clock.advance(Duration::from_secs(2));
    assert!(limiter.check(2).is_ok());
    assert_eq!(limiter.sweeps(), 1);
    assert_eq!(limiter.tracked_keys(), 1, "key 1 is still limited");

    clock.advance(Duration::from_secs(2));
    assert!(limiter.check(3).is_ok());
    assert_eq!(limiter.sweeps(), 2);
    assert_eq!(
        limiter.tracked_keys(),
        1,
        "key 1 is swept, key 2 is still within its window"
    );
}

#[test]
fn sweep_runs_exactly_at_the_interval_and_not_one_nanosecond_before() {
    let (clock, limiter) = fake_limiter(10, 1);
    let interval = Duration::from_secs(10);
    let tick = Duration::from_nanos(1);

    clock.advance(interval.saturating_sub(tick));
    assert!(limiter.check(1).is_ok());
    assert_eq!(limiter.sweeps(), 0, "interval minus 1ns must not sweep");

    clock.advance(tick);
    assert!(limiter.check(2).is_ok());
    assert_eq!(limiter.sweeps(), 1, "exactly the interval must sweep");
    assert!(limiter.check(3).is_ok());
    assert_eq!(limiter.sweeps(), 1, "the same instant never sweeps twice");

    // The next interval is measured from the last sweep, not from construction.
    clock.advance(interval.saturating_sub(tick));
    assert!(limiter.check(4).is_ok());
    assert_eq!(limiter.sweeps(), 1);
    clock.advance(tick);
    assert!(limiter.check(5).is_ok());
    assert_eq!(limiter.sweeps(), 2);
}

#[test]
fn sweep_removes_a_bucket_exactly_at_its_expiry_and_keeps_one_a_nanosecond_younger() {
    // Period 2s: a key used once at t becomes removable at t + 4s. Sweeps
    // run at 2s and 4s, so the second sweep lands exactly on key 1's expiry.
    let (clock, limiter) = fake_limiter(2, 1);
    assert!(limiter.check(1).is_ok());
    clock.advance(Duration::from_nanos(1));
    assert!(limiter.check(2).is_ok());

    clock.advance(Duration::from_secs(2).saturating_sub(Duration::from_nanos(1)));
    assert!(limiter.check(3).is_ok());
    assert_eq!(limiter.sweeps(), 1);
    assert_eq!(
        limiter.tracked_keys(),
        2,
        "nothing is expired at the first sweep: keys 1 and 2"
    );

    clock.advance(Duration::from_secs(2));
    assert!(limiter.check(4).is_ok());
    assert_eq!(limiter.sweeps(), 2);
    // Key 1 expires exactly now and is gone; key 2 expires 1ns later and
    // stays; key 3 is live (key 4 is checked after the sweep).
    assert_eq!(limiter.tracked_keys(), 2, "keys 2 and 3 survived the sweep");
}

#[test]
fn a_swept_key_that_returns_starts_with_a_full_burst() {
    let (clock, limiter) = fake_limiter(10, 3);
    for _ in 0..3 {
        assert!(limiter.check(1).is_ok());
    }
    assert!(limiter.check(1).is_err());
    // Burst of 3 exhausted at t=0: removable at (3 + 1) periods.
    clock.advance(Duration::from_secs(40));
    assert!(limiter.check(2).is_ok());
    assert_eq!(limiter.sweeps(), 1);
    assert_eq!(limiter.tracked_keys(), 0, "key 1 was swept");

    for _ in 0..3 {
        assert!(
            limiter.check(1).is_ok(),
            "a fresh bucket allows the whole burst"
        );
    }
    let rejection = limiter.check(1).unwrap_err();
    assert_eq!(rejection.retry_after_seconds(), 10);
}

#[test]
fn live_buckets_stay_limited_for_checks_racing_the_sweep() {
    let (clock, limiter) = fake_limiter(60, 2);
    // An exhausted live key plus many idle keys that the sweep removes.
    assert!(limiter.check(0).is_ok());
    assert!(limiter.check(0).is_ok());
    for key in 1..=5_000 {
        assert!(limiter.check(key).is_ok());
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
                    if limiter.check(0).is_ok() {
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
    assert!(limiter.check(1).is_ok());
    clock.advance(Duration::from_millis(1500));
    assert!(limiter.check(2).is_ok());
    assert!(limiter.check(2).is_err());
    clock.advance(Duration::from_secs(1));
    // Only the already-tracked key 2 arrives after the interval; its check
    // still sweeps the idle key 1.
    assert!(limiter.check(2).is_ok());
    assert!(limiter.check(2).is_err());
    assert_eq!(limiter.sweeps(), 2);
    assert_eq!(limiter.tracked_keys(), 1);
}

#[test]
fn unexpired_buckets_keep_their_counts_across_a_sweep() {
    let (clock, limiter) = fake_limiter(10, 3);
    for _ in 0..3 {
        assert!(limiter.check(1).is_ok());
    }
    assert!(limiter.check(1).is_err());

    clock.advance(Duration::from_secs(10));
    assert!(limiter.check(2).is_ok());
    assert_eq!(limiter.sweeps(), 1);
    assert_eq!(limiter.tracked_keys(), 1, "the exhausted key 1 is kept");
    // One period replenished exactly one cell; a fresh bucket would allow three.
    assert!(limiter.check(1).is_ok());
    let rejection = limiter.check(1).unwrap_err();
    assert_eq!(rejection.retry_after_seconds(), 10);
}

#[test]
fn explicit_retain_recent_still_works_and_keeps_live_buckets() {
    let (clock, limiter) = fake_limiter(1, 1);
    assert!(limiter.check(1).is_ok());
    assert!(limiter.check(2).is_ok());
    assert!(limiter.check(2).is_err());
    clock.advance(Duration::from_millis(500));
    assert_eq!(limiter.retained_keys(), 2);
    assert!(
        limiter.check(2).is_err(),
        "explicit sweep keeps the exhausted bucket"
    );
    clock.advance(Duration::from_millis(1500));
    assert_eq!(limiter.retained_keys(), 0);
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
                        let _ = limiter.check(round * 100_000 + key);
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
            assert!(limiter.check(interval * per_interval + key).is_ok());
        }
        if interval > 0 {
            peak = peak.max(limiter.tracked_keys());
        }
        clock.advance(Duration::from_secs(1));
    }
    // Each sweep, at the start of an interval, keeps the previous interval's
    // keys (still limited) and removes everything older. Without removal the
    // count would grow by 1 000 per interval.
    assert_eq!(peak, per_interval as usize);
    assert_eq!(limiter.sweeps(), u64::from(intervals - 1));
}

#[tokio::test]
async fn normalized_limiter_sweeps_expired_keys_on_its_check_path() {
    let clock = FakeRelativeClock::default();
    let limiter = NormalizedStringRateLimiter::with_clock(
        crate::rate_limit::RateLimitEnforcement::Enforced,
        &memory_limiter(),
        test_tier(
            aster_forge_cache::GcraLimitConfig::new(
                NonZeroU64::new(60).unwrap(),
                NonZeroU32::new(1).unwrap(),
            )
            .unwrap(),
        ),
        clock.clone(),
    );
    let probe = SweepProbe::new();
    for user in 0..100 {
        assert!(
            limiter
                .check(&format!("User{user}@example.com"))
                .await
                .is_none()
        );
    }
    clock.advance(Duration::from_mins(2));
    assert!(
        probe
            .run(limiter.check(" Fresh@Example.com "))
            .await
            .is_none()
    );
    assert_eq!(probe.sweeps(), 1);
    assert_eq!(probe.tracked_keys(), 0, "the 100 expired users were swept");
    assert!(limiter.check("fresh@example.com").await.is_some());
}

#[tokio::test]
async fn normalized_limiter_retain_recent_removes_expired_keys_on_demand() {
    let clock = FakeRelativeClock::default();
    let limiter = NormalizedStringRateLimiter::with_clock(
        crate::rate_limit::RateLimitEnforcement::Enforced,
        &memory_limiter(),
        test_tier(
            aster_forge_cache::GcraLimitConfig::new(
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
    let probe = SweepProbe::new();
    assert_eq!(probe.retained_keys(|| limiter.retain_recent()), 2);
    clock.advance(Duration::from_secs(30));
    assert_eq!(probe.retained_keys(|| limiter.retain_recent()), 1);
    assert!(
        limiter.check("live").await.is_some(),
        "the live key keeps its count"
    );
}

#[tokio::test]
async fn disabled_normalized_limiter_tracks_nothing() {
    let limiter = NormalizedStringRateLimiter::new(
        crate::rate_limit::RateLimitEnforcement::Disabled,
        &memory_limiter(),
        test_tier(
            aster_forge_cache::GcraLimitConfig::new(
                NonZeroU64::new(1).unwrap(),
                NonZeroU32::new(1).unwrap(),
            )
            .unwrap(),
        ),
    );
    for user in 0..10 {
        assert!(limiter.check(&format!("user{user}")).await.is_none());
    }
    assert_eq!(
        SweepProbe::new().retained_keys(|| limiter.retain_recent()),
        0
    );
}

#[tokio::test]
async fn normalized_string_limiter_trims_and_lowercases_keys() {
    let limiter = NormalizedStringRateLimiter::new(
        crate::rate_limit::RateLimitEnforcement::Enforced,
        &memory_limiter(),
        test_tier(
            aster_forge_cache::GcraLimitConfig::new(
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

/// Key normalization folds ASCII case only (`to_ascii_lowercase`): non-ASCII case variants get
/// their own buckets, which is why products canonicalize identities at their identity layer.
#[tokio::test]
async fn normalized_string_limiter_folds_ascii_case_only() {
    let limiter = NormalizedStringRateLimiter::new(
        crate::rate_limit::RateLimitEnforcement::Enforced,
        &memory_limiter(),
        test_tier(
            aster_forge_cache::GcraLimitConfig::new(
                NonZeroU64::new(60).unwrap(),
                NonZeroU32::new(1).unwrap(),
            )
            .unwrap(),
        ),
    );

    assert!(limiter.check("Admin@Example.com").await.is_none());
    assert!(
        limiter.check("admin@example.com").await.is_some(),
        "ASCII case folds to one bucket"
    );
    for variant in ["\u{FF21}dmin@example.com", "\u{130}dmin@example.com"] {
        assert!(
            limiter.check(variant).await.is_none(),
            "{variant:?} is a distinct bucket"
        );
    }
    // U+212A (Kelvin sign) folds to ASCII `k` under Unicode lowercasing; ASCII-only keeps it apart.
    assert!(limiter.check("Key").await.is_none());
    assert!(
        limiter.check("\u{212A}ey").await.is_none(),
        "Unicode lowercase would fold this into the `key` bucket"
    );
    assert!(limiter.check("ADMIN@example.com").await.is_some());
}
