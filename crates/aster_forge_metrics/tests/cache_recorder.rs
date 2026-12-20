//! The `cache` feature: `CacheClientMetrics` implements `aster_forge_cache`'s recorder trait and
//! counts every cache event under `aster.cache.*`.
#![cfg(feature = "cache")]
#[cfg(feature = "backend-prometheus")]
use aster_forge_cache::{
    CacheEvent, CacheMetricsRecorder, GcraEvent, GcraSource, RedisCircuitReason,
};
use aster_forge_metrics::*;
#[cfg(feature = "backend-prometheus")]
use std::time::Duration;

#[test]
fn a_provider_without_readers_registers_and_records_nothing() {
    let provider = MetricsProvider::builder().build().unwrap();
    let cache = CacheClientMetrics::new(&provider).unwrap();
    let _shared = cache.clone();
    assert!(!provider.enabled());
}

#[cfg(feature = "backend-prometheus")]
fn setup() -> (MetricsProvider, CacheClientMetrics) {
    let provider = MetricsProvider::builder()
        .with_prometheus()
        .unwrap()
        .build()
        .unwrap();
    let cache = CacheClientMetrics::new(&provider).unwrap();
    (provider, cache)
}

#[cfg(feature = "backend-prometheus")]
fn sample(raw: &str, name: &str, labels: &[&str]) -> Vec<f64> {
    raw.lines()
        .filter(|line| {
            line.strip_prefix(name)
                .is_some_and(|rest| rest.starts_with('{') || rest.starts_with(' '))
                && labels.iter().all(|label| line.contains(label))
        })
        .map(|line| line.rsplit_once(' ').unwrap().1.parse().unwrap())
        .collect()
}

#[cfg(feature = "backend-prometheus")]
#[test]
fn it_registers_once_per_provider() {
    let (provider, _cache) = setup();
    assert!(matches!(
        CacheClientMetrics::new(&provider),
        Err(MetricError::DuplicateRegistration)
    ));
    let names: Vec<_> = provider.descriptors().iter().map(|d| d.name).collect();
    for name in [
        "aster.cache.redis.circuit.transitions",
        "aster.cache.redis.command.failures",
        "aster.cache.startup.fallbacks",
        "aster.cache.group.delete.collapses",
        "aster.cache.byte.delete.evictions",
        "aster.cache.gcra.events",
    ] {
        assert_eq!(names.iter().filter(|n| **n == name).count(), 1, "{name}");
    }
}

/// Each event lands on its instrument with its labels; an event with no reason or source
/// publishes no such label.
#[cfg(feature = "backend-prometheus")]
#[tokio::test]
async fn every_event_maps_to_its_instrument_and_labels() {
    let (provider, cache) = setup();
    for event in [
        CacheEvent::RedisCircuitOpened {
            reason: RedisCircuitReason::Unavailable,
        },
        CacheEvent::RedisCircuitOpened {
            reason: RedisCircuitReason::Timeout,
        },
        CacheEvent::RedisCircuitOpened {
            reason: RedisCircuitReason::Timeout,
        },
        CacheEvent::RedisCircuitClosed,
        CacheEvent::RedisCommandFailed { operation: "get" },
        CacheEvent::RedisCommandFailed {
            operation: "gcra_acquire",
        },
        CacheEvent::StartedOnLocalFallback,
        CacheEvent::GroupDeletesCollapsed,
        CacheEvent::ByteDeletesEvicted,
        CacheEvent::Gcra(GcraEvent::RedisUnavailable),
        CacheEvent::Gcra(GcraEvent::RedisUnfit),
        CacheEvent::Gcra(GcraEvent::RedisUnfit),
        CacheEvent::Gcra(GcraEvent::ChecksDeferred),
        CacheEvent::Gcra(GcraEvent::LateChecksFailed),
        CacheEvent::Gcra(GcraEvent::LateChecksFailed),
        CacheEvent::Gcra(GcraEvent::LateChecksFailed),
        CacheEvent::Gcra(GcraEvent::FallbackUsed),
        CacheEvent::Gcra(GcraEvent::FallbackUsed),
        CacheEvent::Gcra(GcraEvent::CapacityExhausted {
            source: GcraSource::LocalFallback,
        }),
    ] {
        cache.record(event);
    }
    let raw = provider
        .export_prometheus(Duration::from_secs(1))
        .await
        .unwrap();
    let transitions = "aster_cache_redis_circuit_transitions_total";
    assert_eq!(
        sample(
            &raw,
            transitions,
            &["state=\"opened\"", "reason=\"unavailable\""]
        ),
        [1.0]
    );
    assert_eq!(
        sample(
            &raw,
            transitions,
            &["state=\"opened\"", "reason=\"timeout\""]
        ),
        [2.0]
    );
    assert_eq!(sample(&raw, transitions, &["state=\"closed\""]), [1.0]);
    assert!(
        !raw.lines().any(|line| line.starts_with(transitions)
            && line.contains("closed")
            && line.contains("reason=")),
        "{raw}"
    );
    let failures = "aster_cache_redis_command_failures_total";
    assert_eq!(sample(&raw, failures, &["operation=\"get\""]), [1.0]);
    assert_eq!(
        sample(&raw, failures, &["operation=\"gcra_acquire\""]),
        [1.0]
    );
    assert_eq!(
        sample(&raw, "aster_cache_startup_fallbacks_total", &[]),
        [1.0]
    );
    assert_eq!(
        sample(&raw, "aster_cache_group_delete_collapses_total", &[]),
        [1.0]
    );
    assert_eq!(
        sample(&raw, "aster_cache_byte_delete_evictions_total", &[]),
        [1.0]
    );
    let gcra = "aster_cache_gcra_events_total";
    assert_eq!(sample(&raw, gcra, &["event=\"redis_unavailable\""]), [1.0]);
    // Each GCRA event under its own name: an unfit Redis is not an unavailable one, and no event
    // lands in a catch-all (#614).
    assert_eq!(sample(&raw, gcra, &["event=\"redis_unfit\""]), [2.0]);
    assert_eq!(sample(&raw, gcra, &["event=\"checks_deferred\""]), [1.0]);
    assert_eq!(sample(&raw, gcra, &["event=\"late_checks_failed\""]), [3.0]);
    assert!(sample(&raw, gcra, &["event=\"other\""]).is_empty(), "{raw}");
    assert_eq!(sample(&raw, gcra, &["event=\"fallback_used\""]), [2.0]);
    assert_eq!(
        sample(
            &raw,
            gcra,
            &["event=\"capacity_exhausted\"", "source=\"local_fallback\""]
        ),
        [1.0]
    );
    provider.shutdown(Duration::from_secs(1)).await.unwrap();
}
