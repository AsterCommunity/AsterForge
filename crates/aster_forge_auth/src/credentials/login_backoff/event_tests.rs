//! The login backoff's log levels (#294): a broken clock warns once per backoff, its clones
//! included, a failure the cache cannot count is DEBUG, an attempt bucket without decisions is
//! edge-triggered, and empty buckets warn at most once a minute with a count.

#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use std::num::{NonZeroU32, NonZeroU64};
use std::sync::Arc;

use aster_forge_cache::{
    CacheBackend, CacheMetrics, GcraFallback, GcraLimitConfig, GcraLimiter, MemoryCache,
    RedisEvictionPolicy,
};
use aster_forge_logging::Level;
use aster_forge_logging::test_support::CapturedLogs;
use aster_forge_utils::time::ManualClock;
use aster_forge_validation::identity::login::LoginIdentifier;
use aster_forge_validation::identity::username::UsernamePolicy;

use super::{
    AttemptBucket, LoginBackoff, LoginBackoffDecision, LoginBackoffKey, LoginBackoffPolicy,
};

/// `value` as a request's resolved client address (no trusted proxies: the peer is the client).
fn client(value: &str) -> aster_forge_utils::net::ClientAddress {
    aster_forge_utils::net::TrustedProxies::default().client_address(value.parse().unwrap(), [])
}

#[tokio::test]
async fn a_clock_before_the_epoch_warns_once_then_debug() {
    let cache: Arc<dyn CacheBackend> = Arc::new(MemoryCache::new(60, CacheMetrics::disabled()));
    let backoff = LoginBackoff::new(
        cache,
        super::tests::limiter().await,
        aster_forge_utils::reverse_dns::ReverseDns::new("com.example.test.login"),
        super::tests::default_policy(),
        Arc::new(ManualClock::new(
            chrono::DateTime::from_timestamp(-5, 0).unwrap(),
        )),
    );
    let identifier = LoginIdentifier::parse("canary", &UsernamePolicy::ASCII_4_TO_16).unwrap();
    let key = LoginBackoffKey::new(&identifier, client("198.51.100.77"));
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

/// Two attempts at once, then one every 10 seconds; the products' backoff otherwise.
fn two_per_ten_seconds() -> LoginBackoffPolicy {
    LoginBackoffPolicy::new(
        super::DEFAULT_LOGIN_BACKOFF_THRESHOLD,
        super::DEFAULT_LOGIN_BACKOFF_WINDOW,
        super::DEFAULT_LOGIN_BACKOFF_INITIAL_DELAY,
        super::DEFAULT_LOGIN_BACKOFF_MAX_DELAY,
        AttemptBucket {
            limit: GcraLimitConfig::new(NonZeroU64::new(10).unwrap(), NonZeroU32::new(2).unwrap())
                .unwrap(),
            fallback: GcraFallback::Local,
        },
    )
    .unwrap()
}

/// A backoff whose attempt buckets live on a memory limiter reading `limiter_clock`, and that
/// reads `clock` itself.
async fn backoff_on(limiter_clock: &ManualClock, clock: &ManualClock) -> LoginBackoff {
    let cache: Arc<dyn CacheBackend> = Arc::new(MemoryCache::new(60, CacheMetrics::disabled()));
    LoginBackoff::new(
        Arc::clone(&cache),
        GcraLimiter::new(
            cache,
            RedisEvictionPolicy::RequireNoEviction,
            Arc::new(limiter_clock.clone()),
        )
        .await
        .unwrap(),
        aster_forge_utils::reverse_dns::ReverseDns::new("com.example.test.login"),
        two_per_ten_seconds(),
        Arc::new(clock.clone()),
    )
}

fn in_range() -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::from_timestamp(1_800_000_000, 0).unwrap()
}

fn identifier(name: &str) -> LoginIdentifier {
    LoginIdentifier::parse(name, &UsernamePolicy::ASCII_4_TO_16).unwrap()
}

/// An attempt bucket that gives no decision (here a clock GCRA cannot represent) warns when it
/// starts, its clones included, repeats at DEBUG, and reports at INFO that it decides again, also
/// when that decision is an empty bucket.
#[tokio::test]
async fn a_bucket_without_decisions_warns_once_then_reports_its_recovery() {
    let limiter_clock = ManualClock::new(in_range());
    let backoff = backoff_on(&limiter_clock, &ManualClock::new(in_range())).await;
    let canary = identifier("canary");
    for _ in 0..2 {
        assert_eq!(backoff.take_account_attempt(&canary).await, None);
    }
    let logs = CapturedLogs::new();
    logs.capture_future(async {
        // About the year 2128, past the latest time GCRA represents.
        limiter_clock.set(chrono::DateTime::from_timestamp(5_000_000_000, 0).unwrap());
        assert_eq!(backoff.take_account_attempt(&canary).await, Some(10));
        assert_eq!(
            backoff.clone().take_account_attempt(&canary).await,
            Some(10)
        );
        limiter_clock.set(in_range());
        assert_eq!(backoff.take_account_attempt(&canary).await, Some(10));
    })
    .await;

    let events: Vec<_> = logs
        .events()
        .into_iter()
        .filter(|event| event.level != Level::Trace)
        .map(|event| (event.level, event.message))
        .collect();
    let no_decision = "login attempt bucket gave no decision; refusing";
    assert_eq!(
        events[..3],
        [
            (Level::Warn, no_decision.to_owned()),
            (Level::Debug, no_decision.to_owned()),
            (Level::Info, "login attempt bucket decides again".to_owned()),
        ]
    );
    assert!(!logs.text().contains("canary"), "{}", logs.text());
}

/// Empty buckets warn at most once a minute per process, with the refusals counted since the
/// last WARN, whichever identifiers ran empty; they never name one.
#[tokio::test]
async fn empty_buckets_warn_at_most_once_a_minute_with_a_count() {
    let clock = ManualClock::new(in_range());
    let backoff = backoff_on(&ManualClock::new(in_range()), &clock).await;
    let logs = CapturedLogs::new();
    logs.capture_future(async {
        for name in ["canary", "sparrow"] {
            let identifier = identifier(name);
            for _ in 0..2 {
                assert_eq!(backoff.take_account_attempt(&identifier).await, None);
            }
            for _ in 0..2 {
                assert_eq!(backoff.take_account_attempt(&identifier).await, Some(10));
            }
        }
        // 59 seconds on: still inside the minute.
        clock.set(in_range() + chrono::TimeDelta::seconds(59));
        assert_eq!(
            backoff
                .clone()
                .take_account_attempt(&identifier("canary"))
                .await,
            Some(10)
        );
        clock.set(in_range() + chrono::TimeDelta::seconds(60));
        assert_eq!(
            backoff.take_account_attempt(&identifier("canary")).await,
            Some(10)
        );
    })
    .await;

    // The cache's own TRACE events aside.
    let events: Vec<_> = logs
        .events()
        .into_iter()
        .filter(|event| event.level != Level::Trace)
        .map(|event| (event.level, event.field("refusals").map(str::to_owned)))
        .collect();
    let debug = (Level::Debug, None);
    assert_eq!(
        events,
        [
            (Level::Warn, Some("1".to_owned())),
            debug.clone(),
            debug.clone(),
            debug.clone(),
            debug,
            (Level::Warn, Some("5".to_owned())),
        ]
    );
    let text = logs.text();
    assert!(
        !text.contains("canary") && !text.contains("sparrow"),
        "{text}"
    );
}

/// A clock stepped back (it ran an hour fast, then was corrected) does not silence the WARN for
/// that hour: a next-WARN time more than a minute ahead is a step, and the WARN comes at once.
#[tokio::test]
async fn a_clock_stepped_back_does_not_silence_the_warn() {
    let clock = ManualClock::new(in_range() + chrono::TimeDelta::hours(1));
    let backoff = backoff_on(&ManualClock::new(in_range()), &clock).await;
    let canary = identifier("canary");
    let logs = CapturedLogs::new();
    logs.capture_future(async {
        for _ in 0..2 {
            assert_eq!(backoff.take_account_attempt(&canary).await, None);
        }
        assert_eq!(backoff.take_account_attempt(&canary).await, Some(10));
        clock.set(in_range());
        assert_eq!(backoff.take_account_attempt(&canary).await, Some(10));
    })
    .await;

    let warns = logs
        .events()
        .iter()
        .filter(|event| event.level == Level::Warn)
        .count();
    assert_eq!(warns, 2, "{}", logs.text());
}
