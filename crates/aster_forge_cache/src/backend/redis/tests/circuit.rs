use aster_forge_logging::{FailureRun, Recovery};

use super::*;

#[test]
fn redis_availability_skips_until_cooldown_expires() {
    let availability = RedisAvailability::default();
    let now = Instant::now();

    assert!(availability.admit(now).is_ok());
    assert_eq!(
        availability.mark_failure(now, Duration::from_secs(5)),
        FailureRun::Started
    );
    assert_eq!(
        availability.admit(now + Duration::from_secs(2)).err(),
        Some(Duration::from_secs(3))
    );
    assert!(availability.admit(now + Duration::from_secs(6)).is_ok());
}

#[test]
fn redis_availability_reports_recovery_once() {
    let availability = RedisAvailability::default();
    let now = Instant::now();

    assert_eq!(
        availability.mark_failure(now, Duration::from_secs(5)),
        FailureRun::Started
    );
    let epoch = availability
        .admit(now + Duration::from_secs(5))
        .expect("the cooldown has passed: a probe is admitted");
    assert_eq!(availability.mark_success(epoch), Recovery::RunEnded);
    assert_eq!(availability.mark_success(epoch), Recovery::Unchanged);
}

#[test]
fn redis_availability_repeated_failures_only_report_transition_once() {
    let availability = RedisAvailability::default();
    let now = Instant::now();

    assert_eq!(
        availability.mark_failure(now, Duration::from_secs(5)),
        FailureRun::Started
    );
    assert_eq!(
        availability.mark_failure(now + Duration::from_secs(1), Duration::from_secs(5)),
        FailureRun::Continued
    );
}

/// An outage opens the circuit once however many operations fail, and its recovery closes
/// it once; a failed probe after the cooldown is still the same outage.
#[tokio::test]
async fn an_outage_reports_one_opening_and_one_closing() {
    use crate::{CacheEvent, RedisCircuitReason};
    let (cache, redis, recorder) = cache_with_recorder();
    redis.set_fail_operations(Faults::Injected);
    for _ in 0..3 {
        assert_eq!(cache.get_bytes("key").await, None);
    }
    cache.set_bytes("key", b"v".to_vec(), Some(60)).await;
    assert_eq!(
        other_events(&recorder),
        [CacheEvent::RedisCircuitOpened {
            reason: RedisCircuitReason::Unavailable
        }]
    );
    // The cooldown expires and the probe fails again: no new opening.
    expire_cooldown(&cache);
    assert_eq!(cache.get_bytes("key").await, Some(b"v".to_vec()));
    assert_eq!(other_events(&recorder), []);
    // Redis is back: the next probe closes the circuit, once.
    redis.set_fail_operations(Faults::Cleared);
    expire_cooldown(&cache);
    cache.set_bytes("key", b"w".to_vec(), Some(60)).await;
    cache.set_bytes("key", b"x".to_vec(), Some(60)).await;
    assert_eq!(other_events(&recorder), [CacheEvent::RedisCircuitClosed]);
}

/// Review regression (#205): after the cooldown expired, a successful probe used to find the
/// circuit already cleared, so recovery was neither logged nor counted.
#[tokio::test]
async fn recovery_after_the_cooldown_is_reported() {
    let (cache, redis, recorder) = cache_with_recorder();
    redis.set_fail_operations(Faults::Injected);
    let _ = cache.get_bytes("key").await;
    let _ = other_events(&recorder);
    redis.set_fail_operations(Faults::Cleared);
    expire_cooldown(&cache);
    let logs = aster_forge_logging::test_support::CapturedLogs::new();
    logs.capture_future(cache.get_bytes("key")).await;
    assert_eq!(
        other_events(&recorder),
        [crate::CacheEvent::RedisCircuitClosed]
    );
    let text = logs.text();
    assert!(text.contains("redis cache recovered"), "{text}");
}

/// Review regression (local round 1): a success admitted before the circuit opened is
/// stale. It answers its caller but neither closes the circuit nor reports recovery, so the
/// cooldown holds; a probe admitted after the opening still closes it.
#[test]
fn a_stale_success_cannot_close_a_newer_opening() {
    let availability = RedisAvailability::default();
    let now = Instant::now();
    let before = availability.admit(now).unwrap();
    assert_eq!(
        availability.mark_failure(now, Duration::from_secs(5)),
        FailureRun::Started
    );
    assert_eq!(
        availability.mark_success(before),
        Recovery::Unchanged,
        "stale: sent before the outage"
    );
    assert_eq!(
        availability.admit(now).err(),
        Some(Duration::from_secs(5)),
        "the cooldown holds"
    );
    // A probe after the cooldown, then a reopening while it is in flight: stale too.
    let probe = availability.admit(now + Duration::from_secs(6)).unwrap();
    assert_eq!(
        availability.mark_failure(now + Duration::from_secs(6), Duration::from_secs(5)),
        FailureRun::Continued
    );
    assert_eq!(availability.mark_success(probe), Recovery::Unchanged);
    assert!(availability.admit(now + Duration::from_secs(7)).is_err());
    // The next probe is current and closes it, once.
    let current = availability.admit(now + Duration::from_secs(12)).unwrap();
    assert_eq!(availability.mark_success(current), Recovery::RunEnded);
    assert_eq!(availability.mark_success(current), Recovery::Unchanged);
    assert!(availability.admit(now + Duration::from_secs(12)).is_ok());
}

/// A timeout opens the circuit with its own reason.
#[tokio::test]
async fn a_timeout_opens_the_circuit_with_its_reason() {
    use crate::{CacheEvent, RedisCircuitReason};
    let (cache, redis, recorder) = cache_with_recorder();
    redis.hang_pings.store(true, Ordering::SeqCst);
    assert!(matches!(
        cache.health_check().await,
        Err(crate::CacheError::RedisHealthCheckTimeout { .. })
    ));
    assert_eq!(
        other_events(&recorder),
        [CacheEvent::RedisCircuitOpened {
            reason: RedisCircuitReason::Timeout
        }]
    );
}

/// Every command error is counted with its operation, and the circuit stays closed.
#[tokio::test]
async fn command_errors_are_counted_per_operation_and_leave_the_circuit_closed() {
    use crate::CacheEvent;
    let (cache, redis, recorder) = cache_with_recorder();
    redis.set_fail_command_errors(Faults::Injected);
    let _ = cache.get_bytes("key").await;
    let _ = cache.get_bytes("key").await;
    cache.set_bytes("key", b"v".to_vec(), Some(60)).await;
    assert_eq!(
        other_events(&recorder),
        [
            CacheEvent::RedisCommandFailed { operation: "get" },
            CacheEvent::RedisCommandFailed { operation: "get" },
            CacheEvent::RedisCommandFailed { operation: "set" },
        ]
    );
    assert!(
        redis_unavailable_for(&cache).is_none(),
        "the circuit stays closed"
    );
}

/// A command error repeats per request: the first of an operation's run warns, its repeats are
/// DEBUG, and its next success logs the recovery at INFO; other operations keep their own runs.
/// Hits and misses are TRACE only, and no event names the key.
#[tokio::test]
async fn command_errors_warn_once_per_operation_and_recover_at_info() {
    use aster_forge_logging::Level;
    use aster_forge_logging::test_support::CapturedLogs;

    let (cache, redis, _recorder) = cache_with_recorder();
    let logs = CapturedLogs::new();
    logs.capture_future(async {
        redis.set_fail_command_errors(Faults::Injected);
        for _ in 0..3 {
            let _ = cache.get_bytes("session:secret-key").await;
        }
        cache
            .set_bytes("session:secret-key", b"v".to_vec(), Some(60))
            .await;
        redis.set_fail_command_errors(Faults::Cleared);
        let _ = cache.get_bytes("session:secret-key").await;
        let _ = cache.get_bytes("session:secret-key").await;
    })
    .await;
    let events = logs.events();
    let text = logs.text();
    let summary: Vec<_> = events
        .iter()
        .filter(|event| event.level <= Level::Debug && event.target.ends_with("backend::redis"))
        .map(|event| (event.level, event.field("operation").unwrap_or_default()))
        .collect();
    assert_eq!(
        summary,
        [
            (Level::Warn, "get"),
            (Level::Debug, "get"),
            (Level::Debug, "get"),
            (Level::Warn, "set"),
            (Level::Info, "get"),
        ],
        "{text}"
    );
    // The failed reads are the local fallback's lookups, the two reads Redis answered are
    // Redis's.
    let lookups: Vec<_> = events
        .iter()
        .filter(|event| event.message == "cache lookup")
        .map(|event| {
            assert_eq!(event.level, Level::Trace);
            (
                event.field("source").unwrap_or_default(),
                event.field("hit").unwrap_or_default(),
            )
        })
        .collect();
    assert_eq!(
        lookups,
        [
            ("local_fallback", "false"),
            ("local_fallback", "false"),
            ("local_fallback", "false"),
            ("redis", "false"),
            ("redis", "false"),
        ],
        "{text}"
    );
    assert!(!text.contains("secret-key"), "{text}");
}
