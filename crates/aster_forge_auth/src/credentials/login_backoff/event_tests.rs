//! The login backoff's log levels (#294): a broken clock warns once per backoff, its clones
//! included, a failure the cache cannot count is DEBUG, and an attempt bucket without decisions
//! is edge-triggered.

use std::sync::Arc;

use aster_forge_cache::{
    CacheBackend, CacheMetrics, GcraLimiter, MemoryCache, RedisEvictionPolicy,
};
use aster_forge_logging::Level;
use aster_forge_logging::test_support::CapturedLogs;
use aster_forge_utils::time::ManualClock;
use aster_forge_validation::identity::login::LoginIdentifier;
use aster_forge_validation::identity::username::UsernamePolicy;

use super::{LoginBackoff, LoginBackoffDecision, LoginBackoffKey, LoginBackoffPolicy};

#[tokio::test]
async fn a_clock_before_the_epoch_warns_once_then_debug() {
    let cache: Arc<dyn CacheBackend> = Arc::new(MemoryCache::new(60, CacheMetrics::disabled()));
    let backoff = LoginBackoff::new(
        cache,
        aster_forge_cache::GcraLimiter::new(
            std::sync::Arc::new(aster_forge_cache::MemoryCache::new(
                60,
                aster_forge_cache::CacheMetrics::disabled(),
            )),
            aster_forge_cache::RedisEvictionPolicy::RequireNoEviction,
            std::sync::Arc::new(aster_forge_utils::time::SystemClock),
        )
        .await
        .unwrap(),
        aster_forge_utils::reverse_dns::ReverseDns::new("com.example.test.login"),
        LoginBackoffPolicy::default(),
        Arc::new(ManualClock::new(
            chrono::DateTime::from_timestamp(-5, 0).unwrap(),
        )),
    );
    let identifier = LoginIdentifier::parse("canary", &UsernamePolicy::ASCII_4_TO_16).unwrap();
    let key = LoginBackoffKey::new(&identifier, "198.51.100.77".parse().unwrap());
    let logs = CapturedLogs::new();
    logs.capture_future(async {
        for _ in 0..3 {
            assert_eq!(
                backoff.record_failure(&key).await,
                LoginBackoffDecision::Allowed
            );
        }
        assert_eq!(
            backoff.clone().check(&key).await,
            LoginBackoffDecision::Allowed
        );
    })
    .await;

    let levels: Vec<_> = logs.events().iter().map(|event| event.level).collect();
    assert_eq!(
        levels,
        [Level::Warn, Level::Debug, Level::Debug, Level::Debug]
    );
    let text = logs.text();
    assert!(!text.contains("canary"), "{text}");
    assert!(!text.contains("198.51.100.77"), "{text}");
}

/// An attempt bucket that gives no decision (here a clock GCRA cannot represent) warns when it
/// starts, its clones included, repeats at DEBUG, and reports once that it decides again.
#[tokio::test]
async fn a_bucket_without_decisions_warns_once_then_reports_its_recovery() {
    let in_range = chrono::DateTime::from_timestamp(1_800_000_000, 0).unwrap();
    // About the year 2128, past the latest time GCRA represents.
    let beyond = chrono::DateTime::from_timestamp(5_000_000_000, 0).unwrap();
    let limiter_clock = ManualClock::new(beyond);
    let cache: Arc<dyn CacheBackend> = Arc::new(MemoryCache::new(60, CacheMetrics::disabled()));
    let backoff = LoginBackoff::new(
        Arc::clone(&cache),
        GcraLimiter::new(
            cache,
            RedisEvictionPolicy::RequireNoEviction,
            Arc::new(limiter_clock.clone()),
        )
        .await
        .unwrap(),
        aster_forge_utils::reverse_dns::ReverseDns::new("com.example.test.login"),
        LoginBackoffPolicy::default(),
        Arc::new(ManualClock::new(in_range)),
    );
    let identifier = LoginIdentifier::parse("canary", &UsernamePolicy::ASCII_4_TO_16).unwrap();
    let refill = LoginBackoffPolicy::default()
        .account_limit()
        .seconds_per_request()
        .get();
    let logs = CapturedLogs::new();
    logs.capture_future(async {
        assert_eq!(
            backoff.take_account_attempt(&identifier).await,
            Some(refill)
        );
        assert_eq!(
            backoff.clone().take_account_attempt(&identifier).await,
            Some(refill)
        );
        limiter_clock.set(in_range);
        assert_eq!(backoff.take_account_attempt(&identifier).await, None);
        assert_eq!(backoff.take_account_attempt(&identifier).await, None);
    })
    .await;

    let levels: Vec<_> = logs.events().iter().map(|event| event.level).collect();
    assert_eq!(levels, [Level::Warn, Level::Debug, Level::Info]);
    assert!(!logs.text().contains("canary"), "{}", logs.text());
}
