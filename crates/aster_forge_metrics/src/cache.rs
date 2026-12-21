//! `aster.cache.*` instruments recorded through `aster_forge_cache`'s metrics hook (feature
//! `cache`).
use crate::{MetricResult, MetricsProvider};
use aster_forge_cache::{
    CacheEvent, CacheMetricsRecorder, GcraEvent, GcraSource, RedisCircuitReason,
};
use std::sync::Arc;

crate::product_metrics! {
    struct CacheClientMetricSet {
        circuit_transitions: counter("", "aster.cache.redis.circuit.transitions", "aster.cache.redis.circuit.transitions under astercosm-metrics/v1.", &["state", "reason"]).with_unit("{transition}"),
        command_failures: counter("", "aster.cache.redis.command.failures", "aster.cache.redis.command.failures under astercosm-metrics/v1.", &["operation"]).with_unit("{failure}"),
        startup_fallbacks: counter("", "aster.cache.startup.fallbacks", "aster.cache.startup.fallbacks under astercosm-metrics/v1.", &[]).with_unit("{fallback}"),
        group_delete_collapses: counter("", "aster.cache.group.delete.collapses", "aster.cache.group.delete.collapses under astercosm-metrics/v1.", &[]).with_unit("{collapse}"),
        byte_delete_evictions: counter("", "aster.cache.byte.delete.evictions", "aster.cache.byte.delete.evictions under astercosm-metrics/v1.", &[]).with_unit("{eviction}"),
        gcra_events: counter("", "aster.cache.gcra.events", "aster.cache.gcra.events under astercosm-metrics/v1.", &["event", "source"]).with_unit("{event}"),
    }
}

/// Cache metrics for `aster_forge_cache`: every runtime degradation the cache reports
/// ([`CacheEvent`]), counted under `aster.cache.*`.
///
/// | Event | Instrument | Labels |
/// | --- | --- | --- |
/// | `RedisCircuitOpened { reason }` | `aster.cache.redis.circuit.transitions` | `state="opened"`, `reason="unavailable"` / `"timeout"` |
/// | `RedisCircuitClosed` | `aster.cache.redis.circuit.transitions` | `state="closed"` |
/// | `RedisCommandFailed { operation }` | `aster.cache.redis.command.failures` | `operation` |
/// | `StartedOnLocalFallback` | `aster.cache.startup.fallbacks` | none |
/// | `GroupDeletesCollapsed` | `aster.cache.group.delete.collapses` | none |
/// | `ByteDeletesEvicted` | `aster.cache.byte.delete.evictions` | none |
/// | `Gcra(..)` | `aster.cache.gcra.events` | `event="redis_unavailable"` / `"fallback_used"` / `"capacity_exhausted"`, and `source="backend"` / `"local_fallback"` for a full bucket map |
///
/// Build it once per provider and pass it to the cache through
/// `aster_forge_cache::CacheMetrics::new(Arc::new(cache_metrics))`; clones share the same
/// instruments. Registering it twice on one provider is a duplicate-registration error.
#[derive(Clone)]
pub struct CacheClientMetrics {
    metrics: Arc<CacheClientMetricSet>,
}

impl CacheClientMetrics {
    /// Registers the `aster.cache.*` instruments on `provider`.
    ///
    /// # Errors
    /// Returns a registration error, without registering anything, when the provider rejects
    /// the schema (for example because it is already registered).
    pub fn new(provider: &MetricsProvider) -> MetricResult<Self> {
        Ok(Self {
            metrics: Arc::new(CacheClientMetricSet::register(provider)?),
        })
    }
}

impl std::fmt::Debug for CacheClientMetrics {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CacheClientMetrics")
            .finish_non_exhaustive()
    }
}

impl CacheMetricsRecorder for CacheClientMetrics {
    fn record(&self, event: CacheEvent) {
        let metrics = &self.metrics;
        match event {
            CacheEvent::RedisCircuitOpened { reason } => {
                let reason = match reason {
                    RedisCircuitReason::Timeout => "timeout",
                    // `RedisCircuitReason` is non-exhaustive: a future reason counts as an
                    // outage until it gets its own label.
                    RedisCircuitReason::Unavailable | _ => "unavailable",
                };
                metrics.circuit_transitions.bind(&["opened", reason]).inc(1);
            }
            CacheEvent::RedisCircuitClosed => {
                metrics.circuit_transitions.bind(&["closed", ""]).inc(1);
            }
            CacheEvent::RedisCommandFailed { operation } => {
                metrics.command_failures.bind(&[operation]).inc(1);
            }
            CacheEvent::StartedOnLocalFallback => metrics.startup_fallbacks.bind(&[]).inc(1),
            CacheEvent::GroupDeletesCollapsed => metrics.group_delete_collapses.bind(&[]).inc(1),
            CacheEvent::ByteDeletesEvicted => metrics.byte_delete_evictions.bind(&[]).inc(1),
            CacheEvent::Gcra(event) => {
                let (event, source) = match event {
                    GcraEvent::RedisUnavailable => ("redis_unavailable", ""),
                    GcraEvent::RedisUnfit => ("redis_unfit", ""),
                    GcraEvent::ChecksDeferred => ("checks_deferred", ""),
                    GcraEvent::LateChecksFailed => ("late_checks_failed", ""),
                    GcraEvent::FallbackUsed => ("fallback_used", ""),
                    GcraEvent::CapacityExhausted { source } => (
                        "capacity_exhausted",
                        match source {
                            GcraSource::Backend => "backend",
                            GcraSource::LocalFallback => "local_fallback",
                        },
                    ),
                    _ => ("other", ""),
                };
                metrics.gcra_events.bind(&[event, source]).inc(1);
            }
            _ => {}
        }
    }
}
