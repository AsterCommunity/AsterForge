use std::sync::Arc;

use aster_forge_runtime::{HealthComponentDetailValue, HealthStatus};
use async_trait::async_trait;

use super::{cache_health_component, check_cache_component};
use crate::{CacheBackend, CacheBackendFailurePolicy, CacheError};

struct FakeCache {
    backend_name: &'static str,
    health: fn() -> crate::Result<()>,
}

impl FakeCache {
    const fn new(backend_name: &'static str) -> Self {
        Self {
            backend_name,
            health: || Ok(()),
        }
    }

    const fn failing(backend_name: &'static str, health: fn() -> crate::Result<()>) -> Self {
        Self {
            backend_name,
            health,
        }
    }
}

#[async_trait]
impl CacheBackend for FakeCache {
    fn backend_name(&self) -> &'static str {
        self.backend_name
    }

    fn scope(&self) -> crate::CacheScope {
        crate::CacheScope::Process
    }

    async fn health_check(&self) -> crate::Result<()> {
        (self.health)()
    }

    async fn get_bytes(&self, _key: &str) -> Option<Vec<u8>> {
        None
    }

    async fn take_bytes(&self, _key: &str) -> Option<Vec<u8>> {
        None
    }

    async fn set_bytes(&self, _key: &str, _value: Vec<u8>, _ttl_secs: Option<u64>) {}

    async fn set_bytes_if_absent(
        &self,
        _key: &str,
        _value: Vec<u8>,
        _ttl_secs: Option<u64>,
    ) -> bool {
        false
    }

    async fn increment(&self, _key: &str, _delta: u64, _ttl_secs: Option<u64>) -> Option<u64> {
        None
    }

    async fn check_gcra_support(
        &self,
        _eviction: crate::RedisEvictionPolicy,
    ) -> Result<(), crate::GcraStartupError> {
        Err(crate::GcraStartupError::Unsupported)
    }

    async fn gcra_acquire(
        &self,
        _ready: &crate::GcraReady,
        _key: &str,
        _limit: crate::GcraLimit,
        _clock: &dyn aster_forge_utils::time::TimeSource,
        _fallback: crate::GcraFallback,
    ) -> Result<crate::GcraOutcome, crate::GcraError> {
        Err(crate::GcraError::Unsupported)
    }

    async fn delete(&self, _key: &str) {}

    async fn lookup_in_group(&self, _group: &crate::CacheGroup, _leaf: &str) -> crate::GroupLookup {
        crate::GroupLookup::uncached()
    }
    async fn fill_in_group(
        &self,
        _fill: crate::GroupFill,
        _value: Vec<u8>,
        _ttl_secs: Option<u64>,
    ) -> bool {
        false
    }
    async fn delete_in_group(&self, _group: &crate::CacheGroup, _leaves: &[&str]) {}
    async fn invalidate_group(&self, _group: &crate::CacheGroup) {}
}

fn text<'a>(report: &'a aster_forge_runtime::HealthComponentReport, key: &str) -> Option<&'a str> {
    report
        .detail(key)
        .and_then(HealthComponentDetailValue::as_text)
}

/// The probe decides: healthy when it passes, unhealthy when it fails for a reason that is not
/// an outage.
#[tokio::test]
async fn cache_component_reports_the_backend_probe_result() {
    let healthy = check_cache_component(
        &FakeCache::new("redis"),
        CacheBackendFailurePolicy::ReturnError,
    )
    .await;
    assert_eq!(healthy.name, "cache");
    assert_eq!(healthy.status, HealthStatus::Healthy);
    assert_eq!(healthy.message, "cache health check succeeded");
    assert_eq!(text(&healthy, "active_backend"), Some("redis"));

    let unhealthy = check_cache_component(
        &FakeCache::failing("redis", || {
            Err(CacheError::InvalidConfiguration {
                field: "backend",
                problem: crate::CacheConfigProblem::UnknownBackend,
            })
        }),
        CacheBackendFailurePolicy::FallbackToMemory,
    )
    .await;
    assert_eq!(unhealthy.status, HealthStatus::Unhealthy);
    assert!(
        unhealthy
            .message
            .contains("cache backend 'redis' health check failed"),
        "{}",
        unhealthy.message
    );
    assert_eq!(text(&unhealthy, "active_backend"), Some("redis"));
}

/// Redis unavailable (the circuit is open, or the probe timed out): degraded when the product
/// built the cache to run on its local fallback (`FallbackToMemory`), unhealthy as before when it
/// did not (`ReturnError`: several instances share Redis) (#614).
#[tokio::test]
async fn an_unavailable_redis_is_degraded_only_under_fallback_to_memory() {
    for health in [
        (|| {
            Err(CacheError::RedisFallbackMode {
                remaining_ms: 4_000,
            })
        }) as fn() -> _,
        || Err(CacheError::RedisHealthCheckTimeout { timeout_ms: 250 }),
    ] {
        let report = check_cache_component(
            &FakeCache::failing("redis", health),
            CacheBackendFailurePolicy::ReturnError,
        )
        .await;
        assert_eq!(report.status, HealthStatus::Unhealthy, "{}", report.message);
        assert_eq!(text(&report, "fallback"), None);
        let report = check_cache_component(
            &FakeCache::failing("redis", health),
            CacheBackendFailurePolicy::FallbackToMemory,
        )
        .await;
        assert_eq!(report.status, HealthStatus::Degraded, "{}", report.message);
        assert!(
            report.message.contains("serving from its local fallback"),
            "{}",
            report.message
        );
        assert_eq!(text(&report, "active_backend"), Some("redis"));
        assert_eq!(text(&report, "fallback"), Some("local"));
    }
}

/// Redis answers but failed GCRA's deferred checks: degraded, with the reason (#614).
#[tokio::test]
async fn failed_deferred_gcra_checks_are_degraded_with_the_reason() {
    let report = check_cache_component(
        &FakeCache::failing("redis", || {
            Err(CacheError::GcraChecksFailed(
                crate::GcraStartupError::RedisVersionUnsupported {
                    found: "4.0.14".into(),
                    required: "5.0",
                },
            ))
        }),
        CacheBackendFailurePolicy::FallbackToMemory,
    )
    .await;
    assert_eq!(report.status, HealthStatus::Degraded);
    assert!(
        report.message.contains("redis failed the GCRA checks"),
        "{}",
        report.message
    );
    assert_eq!(text(&report, "gcra"), Some("fallback"));
}

#[tokio::test]
async fn cache_health_component_registers_diagnostics_component() {
    let cache = Arc::new(FakeCache::new("memory")) as Arc<dyn CacheBackend>;

    let mut registry = aster_forge_runtime::RuntimeComponentRegistry::configured(|registry| {
        aster_forge_runtime::RuntimeComponentBundle::register(
            cache_health_component(cache, CacheBackendFailurePolicy::ReturnError),
            registry,
        );
    });

    let descriptor = registry
        .descriptor(super::CACHE_COMPONENT)
        .expect("cache component should be registered");
    assert_eq!(descriptor.health_checks.len(), 1);

    let report = registry
        .run_health(aster_forge_runtime::HealthCheckScope::Diagnostics)
        .await;
    assert_eq!(report.status(), HealthStatus::Healthy);
}
