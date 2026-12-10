//! The login backoff's log levels (#294): a broken clock warns once per backoff, its clones
//! included, and a failure the cache cannot count is DEBUG.

use std::sync::Arc;

use aster_forge_cache::{CacheBackend, CacheMetrics, MemoryCache};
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
