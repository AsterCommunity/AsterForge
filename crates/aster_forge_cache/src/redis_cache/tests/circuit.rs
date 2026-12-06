use super::*;

#[test]
fn redis_availability_skips_until_cooldown_expires() {
    let availability = RedisAvailability::default();
    let now = Instant::now();

    assert!(availability.unavailable_for(now).is_none());
    assert!(availability.mark_failure(now, Duration::from_secs(5)));
    assert_eq!(
        availability.unavailable_for(now + Duration::from_secs(2)),
        Some(Duration::from_secs(3))
    );
    assert!(
        availability
            .unavailable_for(now + Duration::from_secs(6))
            .is_none()
    );
}

#[test]
fn redis_availability_reports_recovery_once() {
    let availability = RedisAvailability::default();
    let now = Instant::now();

    assert!(availability.mark_failure(now, Duration::from_secs(5)));
    let epoch = availability.epoch();
    assert!(availability.mark_success(epoch));
    assert!(!availability.mark_success(epoch));
}

#[test]
fn redis_availability_repeated_failures_only_report_transition_once() {
    let availability = RedisAvailability::default();
    let now = Instant::now();

    assert!(availability.mark_failure(now, Duration::from_secs(5)));
    assert!(!availability.mark_failure(now + Duration::from_secs(1), Duration::from_secs(5)));
}

/// An outage opens the circuit once however many operations fail, and its recovery closes
/// it once; a failed probe after the cooldown is still the same outage.
#[tokio::test]
async fn an_outage_reports_one_opening_and_one_closing() {
    use crate::{CacheEvent, RedisCircuitReason};
    let (cache, redis, recorder) = cache_with_recorder();
    redis.set_fail_operations(true);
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
    redis.set_fail_operations(false);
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
    redis.set_fail_operations(true);
    let _ = cache.get_bytes("key").await;
    let _ = other_events(&recorder);
    redis.set_fail_operations(false);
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
    assert!(availability.mark_failure(now, Duration::from_secs(5)));
    assert!(
        !availability.mark_success(before),
        "stale: sent before the outage"
    );
    assert_eq!(
        availability.unavailable_for(now),
        Some(Duration::from_secs(5)),
        "the cooldown holds"
    );
    // A probe after the cooldown, then a reopening while it is in flight: stale too.
    let probe = availability.admit(now + Duration::from_secs(6)).unwrap();
    assert!(!availability.mark_failure(now + Duration::from_secs(6), Duration::from_secs(5)));
    assert!(!availability.mark_success(probe));
    assert!(
        availability
            .unavailable_for(now + Duration::from_secs(7))
            .is_some()
    );
    // The next probe is current and closes it, once.
    let current = availability.admit(now + Duration::from_secs(12)).unwrap();
    assert!(availability.mark_success(current));
    assert!(!availability.mark_success(current));
    assert!(
        availability
            .unavailable_for(now + Duration::from_secs(12))
            .is_none()
    );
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
    redis.set_fail_command_errors(true);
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
        cache.redis_unavailable_for().is_none(),
        "the circuit stays closed"
    );
}
