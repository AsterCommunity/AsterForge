//! GCRA's checks deferred because Redis was unreachable at startup (#614): pending, passed late,
//! failed late and rechecked.

use super::*;
use crate::{
    CacheBackendFailurePolicy, CacheError, GcraEvent, GcraFallback, GcraSource, GcraStartupError,
    RedisEvictionPolicy,
};

/// A cache as `create_cache` leaves it under `FallbackToMemory` when Redis did not answer: the
/// fallback circuit open, Redis still down.
fn started_on_local_fallback() -> (
    RedisCacheInner<Arc<FakeRedisClient>>,
    Arc<FakeRedisClient>,
    Arc<crate::rate::gcra::tests::CountingRecorder>,
) {
    let (mut cache, redis, recorder) = cache_with_recorder();
    cache.failure_policy = CacheBackendFailurePolicy::FallbackToMemory;
    redis.set_fail_operations(true);
    open_fallback_circuit(&cache);
    (cache, redis, recorder)
}

async fn acquire(cache: &RedisCacheInner<Arc<FakeRedisClient>>) -> GcraSource {
    cache
        .gcra_acquire(
            &crate::GcraReady::for_tests(),
            "acct:7f3a9c",
            gcra_limit(Duration::from_secs(1), 5),
            &manual_clock(GCRA_T0),
            GcraFallback::Local,
        )
        .await
        .expect("a decision")
        .source()
}

/// Lets the next deferred check run now, as if a failed check's cooldown had passed.
async fn expire_recheck(cache: &RedisCacheInner<Arc<FakeRedisClient>>) {
    let past = Instant::now()
        .checked_sub(REDIS_CACHE_FALLBACK_COOLDOWN)
        .expect("the monotonic clock is past one cooldown");
    let mut state = cache.gcra_checks.state.lock().await;
    let (_, retry_at) = state
        .as_mut()
        .and_then(|deferred| deferred.failed.as_mut())
        .expect("a failed check");
    *retry_at = past;
}

/// The lines of `logs` at `level`.
fn lines_at(logs: &aster_forge_logging::test_support::CapturedLogs, level: &str) -> Vec<String> {
    logs.text()
        .lines()
        .filter(|line| line.contains(level))
        .map(str::to_string)
        .collect()
}

/// `ReturnError` keeps the startup rule: a Redis that does not answer the checks stops the
/// limiter. Only `FallbackToMemory` defers them.
#[tokio::test]
async fn an_unavailable_redis_stops_the_limiter_unless_the_cache_started_on_its_fallback() {
    let (cache, redis, recorder) = cache_with_recorder();
    redis.set_fail_operations(true);
    assert!(matches!(
        cache
            .check_gcra_support(RedisEvictionPolicy::RequireNoEviction)
            .await,
        Err(GcraStartupError::RedisUnavailable {
            command: "INFO server",
            ..
        })
    ));
    assert!(!cache.gcra_checks.owed());
    assert_eq!(events(&recorder), []);

    let (cache, _redis, recorder) = started_on_local_fallback();
    let logs = aster_forge_logging::test_support::CapturedLogs::new();
    logs.capture_future(cache.check_gcra_support(RedisEvictionPolicy::RequireNoEviction))
        .await
        .expect("deferred, not refused");
    assert!(cache.gcra_checks.owed());
    assert_eq!(events(&recorder), [GcraEvent::ChecksDeferred]);
    let warnings = lines_at(&logs, "WARN");
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("deferred"), "{warnings:?}");
}

/// A Redis that answers and fails a check stops the limiter at startup even under
/// `FallbackToMemory`: only an unavailable Redis is deferred.
#[tokio::test]
async fn a_redis_that_answers_and_fails_still_stops_the_limiter() {
    let (mut cache, redis, _recorder) = cache_with_recorder();
    cache.failure_policy = CacheBackendFailurePolicy::FallbackToMemory;
    redis.script_info("server", FakeInfo::Reply("redis_version:4.0.14\r\n".into()));
    assert!(matches!(
        cache
            .check_gcra_support(RedisEvictionPolicy::RequireNoEviction)
            .await,
        Err(GcraStartupError::RedisVersionUnsupported { .. })
    ));
    assert!(!cache.gcra_checks.owed());
}

/// Redis unreachable at startup, then back and fit: until it answers, GCRA uses the caller's
/// fallback without reaching Redis; the first acquisition the circuit lets through runs the
/// checks, and from then on Redis decides. No restart, no new limiter.
#[tokio::test]
async fn a_redis_that_comes_back_fit_takes_over_gcra_without_a_restart() {
    let (cache, redis, recorder) = started_on_local_fallback();
    cache
        .check_gcra_support(RedisEvictionPolicy::RequireNoEviction)
        .await
        .expect("deferred");
    let _ = events(&recorder);

    assert_eq!(acquire(&cache).await, GcraSource::LocalFallback);
    // The circuit's cooldown has passed, but Redis is still down: the probe fails and reopens it.
    expire_cooldown(&cache);
    assert_eq!(acquire(&cache).await, GcraSource::LocalFallback);
    assert!(
        cache.redis_unavailable_for().is_some(),
        "the probe reopened the circuit"
    );
    assert_eq!(redis.gcra_call_count(), 0);
    assert_eq!(
        events(&recorder),
        [
            GcraEvent::RedisUnavailable,
            GcraEvent::FallbackUsed,
            GcraEvent::RedisUnavailable,
            GcraEvent::FallbackUsed,
        ]
    );

    redis.set_fail_operations(false);
    expire_cooldown(&cache);
    let logs = aster_forge_logging::test_support::CapturedLogs::new();
    let source = logs.capture_future(acquire(&cache)).await;
    assert_eq!(source, GcraSource::Backend);
    assert!(!cache.gcra_checks.owed());
    assert_eq!(redis.gcra_call_count(), 1);
    assert!(
        logs.text().contains("GCRA checks passed"),
        "{}",
        logs.text()
    );
    assert_eq!(acquire(&cache).await, GcraSource::Backend);
    assert_eq!(redis.gcra_call_count(), 2);
    assert_eq!(events(&recorder), []);
    assert!(cache.health_check().await.is_ok());
}

/// Redis unreachable at startup, then back but unfit (too old): GCRA stays on the fallback and
/// never reaches Redis, health is degraded with the reason, the failure is logged at ERROR once
/// per failing run and counted for every check; once Redis is fixed, the next check passes and
/// Redis decides.
#[tokio::test]
async fn a_redis_that_comes_back_unfit_keeps_gcra_on_the_fallback_until_fixed() {
    let (cache, redis, recorder) = started_on_local_fallback();
    cache
        .check_gcra_support(RedisEvictionPolicy::RequireNoEviction)
        .await
        .expect("deferred");
    let _ = events(&recorder);

    redis.set_fail_operations(false);
    redis.script_info("server", FakeInfo::Reply("redis_version:4.0.14\r\n".into()));
    expire_cooldown(&cache);
    let logs = aster_forge_logging::test_support::CapturedLogs::new();
    let first = logs.capture_future(acquire(&cache)).await;
    assert_eq!(first, GcraSource::LocalFallback);
    // Redis answered: the circuit is closed, only GCRA stays on the fallback.
    assert_eq!(cache.redis_unavailable_for(), None);
    // Within the recheck cooldown nothing is checked again.
    let second = logs.capture_future(acquire(&cache)).await;
    assert_eq!(second, GcraSource::LocalFallback);
    let Err(CacheError::GcraChecksFailed(GcraStartupError::RedisVersionUnsupported {
        found, ..
    })) = logs.capture_future(cache.health_check()).await
    else {
        panic!("health reports the failed checks");
    };
    assert_eq!(found, "4.0.14");
    expire_recheck(&cache).await;
    let third = logs.capture_future(acquire(&cache)).await;
    assert_eq!(third, GcraSource::LocalFallback);
    assert_eq!(redis.gcra_call_count(), 0);
    let errors = lines_at(&logs, "ERROR");
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(errors[0].contains("deferred GCRA checks"), "{errors:?}");
    let counted = events(&recorder)
        .into_iter()
        .filter(|event| *event == GcraEvent::LateChecksFailed)
        .count();
    assert_eq!(counted, 2, "the first check and the recheck");

    redis.script_info("server", FakeInfo::Reply("redis_version:7.2.4\r\n".into()));
    expire_recheck(&cache).await;
    assert_eq!(acquire(&cache).await, GcraSource::Backend);
    assert_eq!(redis.gcra_call_count(), 1);
    assert!(cache.health_check().await.is_ok());
}

/// The health check reruns owed checks too, so a product without GCRA traffic still sees the
/// failure, and a fit Redis clears them without an acquisition.
#[tokio::test]
async fn the_health_check_reruns_the_owed_checks() {
    let (cache, redis, _recorder) = started_on_local_fallback();
    cache
        .check_gcra_support(RedisEvictionPolicy::AcceptEvictionRisk)
        .await
        .expect("deferred");
    assert!(matches!(
        cache.health_check().await,
        Err(CacheError::RedisFallbackMode { .. })
    ));

    redis.set_fail_operations(false);
    redis.script_info("server", FakeInfo::Denied);
    expire_cooldown(&cache);
    assert!(matches!(
        cache.health_check().await,
        Err(CacheError::GcraChecksFailed(
            GcraStartupError::RedisCheckRefused {
                command: "INFO server",
                ..
            }
        ))
    ));

    redis.script_info("server", FakeInfo::Reply("redis_version:7.2.4\r\n".into()));
    expire_recheck(&cache).await;
    assert!(cache.health_check().await.is_ok());
    assert!(!cache.gcra_checks.owed());
    assert_eq!(acquire(&cache).await, GcraSource::Backend);
}
