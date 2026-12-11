//! `CacheBackend::gcra_acquire` contract, reached the only way products can, through
//! `GcraLimiter`, for backends that decide with the injected clock (the memory backend, and
//! wrappers that forward to it). Every scenario uses its own keys and a
//! manual clock, so it is deterministic. The Redis backend decides with the Redis server clock;
//! `tests/redis_container.rs` covers it with real time, and the crate's unit tests compare its
//! script with this arithmetic exactly.

#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;

use aster_forge_utils::time::{ManualClock, TimeSource};
use chrono::{DateTime, Utc};

use aster_forge_cache::{
    CacheBackend, GcraDecision, GcraError, GcraFallback, GcraLimit, GcraLimiter, GcraSource,
    MAX_GCRA_KEY_BYTES, MAX_GCRA_SPAN, RedisEvictionPolicy,
};

/// A manual clock reading `micros` since the Unix epoch.
pub fn manual_clock(micros: u64) -> ManualClock {
    ManualClock::new(at_micros(micros))
}

/// `micros` since the Unix epoch.
pub fn at_micros(micros: u64) -> DateTime<Utc> {
    DateTime::from_timestamp_micros(i64::try_from(micros).unwrap()).unwrap()
}

/// A clock reading what `clock` reads now, which later moves of `clock` leave alone.
#[expect(
    clippy::disallowed_methods,
    reason = "the test copies the time it set on its own ManualClock"
)]
fn frozen_copy(clock: &ManualClock) -> ManualClock {
    ManualClock::new(clock.now())
}

/// A limiter on `cache` reading `clock` as it is now.
async fn limiter(cache: &Arc<dyn CacheBackend>, clock: &ManualClock) -> GcraLimiter {
    GcraLimiter::new(
        Arc::clone(cache),
        RedisEvictionPolicy::RequireNoEviction,
        Arc::new(frozen_copy(clock)),
    )
    .await
    .expect("the backend passes the GCRA startup checks")
}

const T0: u64 = 1_800_000_000_000_000;
const SECOND: u64 = 1_000_000;

fn limit(period: Duration, burst: u32) -> GcraLimit {
    GcraLimit::new(period, NonZeroU32::new(burst).unwrap()).unwrap()
}

/// Acquires under `Refuse` and checks the backend decided by itself.
async fn acquire(
    cache: &Arc<dyn CacheBackend>,
    key: &str,
    limit: GcraLimit,
    clock: &ManualClock,
) -> Result<GcraDecision, GcraError> {
    limiter(cache, clock)
        .await
        .acquire(key, limit, GcraFallback::Refuse)
        .await
        .map(|outcome| {
            assert_eq!(outcome.source(), GcraSource::Backend);
            outcome.decision()
        })
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "compared directly with what `acquire` returns"
)]
const fn allowed(remaining: u32) -> Result<GcraDecision, GcraError> {
    Ok(GcraDecision::Allowed { remaining })
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "compared directly with what `acquire` returns"
)]
const fn limited(retry_after: Duration) -> Result<GcraDecision, GcraError> {
    Ok(GcraDecision::Limited { retry_after })
}

/// Exactly `B` at once (remaining counts down), `B + 1` limited for exactly one period, the next
/// admitted exactly one period later and not a microsecond or a nanosecond before.
pub async fn burst_then_one_per_period(cache: Arc<dyn CacheBackend>, prefix: &str) {
    let key = format!("{prefix}:bucket");
    let period = Duration::from_secs(10);
    let limit = limit(period, 3);
    let clock = manual_clock(T0);
    for remaining in [2, 1, 0] {
        assert_eq!(
            acquire(&cache, &key, limit, &clock).await,
            allowed(remaining)
        );
    }
    assert_eq!(acquire(&cache, &key, limit, &clock).await, limited(period));
    // A nanosecond before the period reads as the microsecond before it.
    clock.set(at_micros(T0 + 10 * SECOND - 1));
    assert_eq!(
        acquire(&cache, &key, limit, &clock).await,
        limited(Duration::from_micros(1))
    );
    clock.set(at_micros(T0 + 10 * SECOND));
    assert_eq!(acquire(&cache, &key, limit, &clock).await, allowed(0));
    assert_eq!(acquire(&cache, &key, limit, &clock).await, limited(period));
    clock.set(at_micros(T0 + 15 * SECOND));
    assert_eq!(
        acquire(&cache, &key, limit, &clock).await,
        limited(period / 2)
    );
    // Idle for longer than the span: full again.
    clock.set(at_micros(T0 + 100 * SECOND));
    assert_eq!(acquire(&cache, &key, limit, &clock).await, allowed(2));
    // Another key is independent.
    assert_eq!(
        acquire(&cache, &format!("{prefix}:other"), limit, &clock).await,
        allowed(2)
    );
}

/// `burst = 1`: one attempt per period, never two.
pub async fn burst_of_one(cache: Arc<dyn CacheBackend>, prefix: &str) {
    let key = format!("{prefix}:single");
    let limit = limit(Duration::from_millis(1_500), 1);
    let clock = manual_clock(T0);
    assert_eq!(acquire(&cache, &key, limit, &clock).await, allowed(0));
    for offset in [0, 1, 750_000, 1_499_999] {
        clock.set(at_micros(T0 + offset));
        assert_eq!(
            acquire(&cache, &key, limit, &clock).await,
            limited(Duration::from_micros(1_500_000 - offset))
        );
    }
    clock.set(at_micros(T0 + 1_500_000));
    assert_eq!(acquire(&cache, &key, limit, &clock).await, allowed(0));
}

/// Limited attempts cost nothing: hammering a spent bucket does not push the next admission
/// back, and `retry_after` is exact and never zero.
pub async fn limited_attempts_cost_no_budget(cache: Arc<dyn CacheBackend>, prefix: &str) {
    let key = format!("{prefix}:spent");
    let limit = limit(Duration::from_secs(1), 2);
    let clock = manual_clock(T0);
    for _ in 0..2 {
        assert!(matches!(
            acquire(&cache, &key, limit, &clock).await,
            Ok(GcraDecision::Allowed { .. })
        ));
    }
    for step in 0..100_u64 {
        let offset = step * 9_999;
        clock.set(at_micros(T0 + offset));
        assert_eq!(
            acquire(&cache, &key, limit, &clock).await,
            limited(Duration::from_micros(SECOND - offset)),
            "{step}"
        );
    }
    clock.set(at_micros(T0 + SECOND));
    assert_eq!(acquire(&cache, &key, limit, &clock).await, allowed(0));
}

/// A clock that steps back is measured against the stored TAT: limited more, never admitted
/// early, and the `retry_after` hint stays at most one period however far the clock stepped
/// (#219).
pub async fn a_clock_stepping_back_is_never_admitted_early(
    cache: Arc<dyn CacheBackend>,
    prefix: &str,
) {
    let key = format!("{prefix}:step-back");
    let period = Duration::from_secs(10);
    let limit = limit(period, 2);
    let clock = manual_clock(T0 + 100 * SECOND);
    assert_eq!(acquire(&cache, &key, limit, &clock).await, allowed(1));
    clock.set(at_micros(T0));
    for _ in 0..2 {
        assert_eq!(acquire(&cache, &key, limit, &clock).await, limited(period));
    }
    clock.set(at_micros(T0 + 100 * SECOND - 1));
    assert_eq!(
        acquire(&cache, &key, limit, &clock).await,
        limited(Duration::from_micros(1))
    );
    clock.set(at_micros(T0 + 100 * SECOND));
    assert_eq!(acquire(&cache, &key, limit, &clock).await, allowed(0));
}

/// The largest span and burst decide exactly; keys and clocks out of range are structured
/// errors that change nothing.
pub async fn extremes_and_invalid_input(cache: Arc<dyn CacheBackend>, prefix: &str) {
    let clock = manual_clock(T0);
    let widest = limit(MAX_GCRA_SPAN, 1);
    let key = format!("{prefix}:huge");
    assert_eq!(acquire(&cache, &key, widest, &clock).await, allowed(0));
    clock.set(at_micros(T0 + SECOND));
    assert_eq!(
        acquire(&cache, &key, widest, &clock).await,
        limited(MAX_GCRA_SPAN.saturating_sub(Duration::from_secs(1)))
    );

    let many = GcraLimit::new(Duration::from_micros(1), NonZeroU32::MAX).unwrap();
    assert_eq!(
        acquire(&cache, &format!("{prefix}:wide"), many, &clock).await,
        allowed(u32::MAX - 1)
    );

    let small = limit(Duration::from_secs(1), 1);
    let long_key = |len: usize| format!("{prefix}:{}", "k".repeat(len - prefix.len() - 1));
    assert!(
        acquire(&cache, &long_key(MAX_GCRA_KEY_BYTES), small, &clock)
            .await
            .is_ok()
    );
    assert_eq!(
        acquire(&cache, &long_key(MAX_GCRA_KEY_BYTES + 1), small, &clock).await,
        Err(GcraError::InvalidKey {
            len: MAX_GCRA_KEY_BYTES + 1,
            max: MAX_GCRA_KEY_BYTES
        })
    );

    let range = format!("{prefix}:range");
    // 2^53 µs (about the year 2255) is twice the accepted range yet representable as a
    // `SystemTime` on every platform (Windows counts 100 ns units in an i64, about 29,000 years).
    for micros in [(1_u64 << 52) + 1, 1_u64 << 53] {
        clock.set(at_micros(micros));
        assert_eq!(
            acquire(&cache, &range, small, &clock).await,
            Err(GcraError::ClockOutOfRange)
        );
    }
    // The epoch itself and the last representable microsecond decide.
    for micros in [0, 1_u64 << 52] {
        clock.set(at_micros(micros));
        assert_eq!(
            acquire(&cache, &format!("{prefix}:edge-{micros}"), small, &clock).await,
            allowed(0)
        );
    }
}

/// The first acquisition on an empty bucket of one is admitted by the backend itself, and the
/// outcome's accessors agree with its decision.
pub async fn first_acquisition_and_accessors(cache: Arc<dyn CacheBackend>, prefix: &str) {
    let clock = manual_clock(T0);
    let outcome = limiter(&cache, &clock)
        .await
        .acquire(
            &format!("{prefix}:first"),
            limit(Duration::from_secs(1), 1),
            GcraFallback::Refuse,
        )
        .await
        .unwrap();
    assert_eq!(outcome.decision(), GcraDecision::Allowed { remaining: 0 });
    assert_eq!(outcome.source(), GcraSource::Backend);
    assert!(outcome.is_allowed());
}

/// `M > B` concurrent attempts on one bucket admit exactly `B`, each with a distinct remaining
/// count.
pub async fn a_concurrent_burst_admits_exactly_the_burst(
    cache: Arc<dyn CacheBackend>,
    prefix: &str,
) {
    const ATTEMPTS: usize = 48;
    let clock = Arc::new(manual_clock(T0));
    for burst in [1_u32, 5, 47] {
        let key = format!("{prefix}:burst-{burst}");
        let limit = limit(Duration::from_mins(1), burst);
        let barrier = Arc::new(tokio::sync::Barrier::new(ATTEMPTS));
        let tasks: Vec<_> = (0..ATTEMPTS)
            .map(|_| {
                let (cache, clock, barrier, key) = (
                    Arc::clone(&cache),
                    Arc::clone(&clock),
                    Arc::clone(&barrier),
                    key.clone(),
                );
                tokio::spawn(async move {
                    barrier.wait().await;
                    acquire(&cache, &key, limit, &clock).await
                })
            })
            .collect();
        let mut admitted = Vec::new();
        for task in tasks {
            match task.await.unwrap() {
                Ok(GcraDecision::Allowed { remaining }) => admitted.push(remaining),
                Ok(GcraDecision::Limited { retry_after }) => {
                    assert_eq!(retry_after, Duration::from_mins(1));
                }
                other => panic!("{other:?}"),
            }
        }
        admitted.sort_unstable();
        assert_eq!(admitted, (0..burst).collect::<Vec<_>>(), "burst {burst}");
    }
}

/// Byte-API calls on the same name never reach a bucket.
pub async fn the_byte_api_cannot_reach_buckets(cache: Arc<dyn CacheBackend>, prefix: &str) {
    let key = format!("{prefix}:isolated");
    let limit = limit(Duration::from_mins(1), 1);
    let clock = manual_clock(T0);
    assert_eq!(acquire(&cache, &key, limit, &clock).await, allowed(0));
    assert_eq!(cache.get_bytes(&key).await, None);
    cache.set_bytes(&key, b"0".to_vec(), Some(60)).await;
    cache.delete(&key).await;
    cache.delete_many(std::slice::from_ref(&key)).await;
    cache
        .invalidate_group(&aster_forge_cache::CacheGroup::new("isolated"))
        .await;
    assert_eq!(
        acquire(&cache, &key, limit, &clock).await,
        limited(Duration::from_mins(1))
    );
}

/// Runs every scenario on handles to one backend.
pub async fn run_all<F, Fut>(prefix: &str, cache: F)
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Arc<dyn CacheBackend>>,
{
    burst_then_one_per_period(cache().await, &format!("{prefix}:burst")).await;
    burst_of_one(cache().await, &format!("{prefix}:one")).await;
    limited_attempts_cost_no_budget(cache().await, &format!("{prefix}:spent")).await;
    a_clock_stepping_back_is_never_admitted_early(cache().await, &format!("{prefix}:back")).await;
    extremes_and_invalid_input(cache().await, &format!("{prefix}:extreme")).await;
    first_acquisition_and_accessors(cache().await, &format!("{prefix}:first")).await;
    a_concurrent_burst_admits_exactly_the_burst(cache().await, &format!("{prefix}:race")).await;
    the_byte_api_cannot_reach_buckets(cache().await, &format!("{prefix}:bytes")).await;
}
