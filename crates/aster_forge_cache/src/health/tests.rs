use std::sync::Arc;

use aster_forge_runtime::{HealthComponentDetailValue, HealthStatus};
use async_trait::async_trait;

use super::{cache_health_component, check_cache_component};
use crate::{CacheBackend, CacheConfig};

struct FakeCache {
    backend_name: &'static str,
    healthy: bool,
}

impl FakeCache {
    const fn new(backend_name: &'static str) -> Self {
        Self {
            backend_name,
            healthy: true,
        }
    }

    const fn unhealthy(backend_name: &'static str) -> Self {
        Self {
            backend_name,
            healthy: false,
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
        if self.healthy {
            Ok(())
        } else {
            Err(crate::CacheError::RedisHealthCheckTimeout { timeout_ms: 250 })
        }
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

#[tokio::test]
async fn cache_component_reports_configured_backend_fallback() {
    let config = CacheConfig {
        backend: "redis".to_string(),
        endpoint: "redis://example.com:6379/0".into(),
        default_ttl: 60,
    };
    let cache = FakeCache::new("memory");

    let report = check_cache_component(&config, &cache).await;

    assert_eq!(report.name, "cache");
    assert_eq!(report.status, HealthStatus::Degraded);
    assert_eq!(
        report.message,
        "configured cache backend 'redis' is using active backend 'memory'"
    );
    assert_eq!(
        report
            .detail("configured_backend")
            .and_then(HealthComponentDetailValue::as_text),
        Some("redis")
    );
    assert_eq!(
        report
            .detail("active_backend")
            .and_then(HealthComponentDetailValue::as_text),
        Some("memory")
    );
}

#[tokio::test]
async fn cache_component_reports_active_backend_probe_result() {
    let config = CacheConfig {
        backend: "redis".to_string(),
        endpoint: "redis://example.com:6379/0".into(),
        default_ttl: 60,
    };

    let healthy = check_cache_component(&config, &FakeCache::new("redis")).await;
    assert_eq!(healthy.status, HealthStatus::Healthy);
    assert_eq!(healthy.message, "cache health check succeeded");
    assert_eq!(
        healthy
            .detail("active_backend")
            .and_then(HealthComponentDetailValue::as_text),
        Some("redis")
    );

    let degraded = check_cache_component(&config, &FakeCache::unhealthy("redis")).await;
    assert_eq!(degraded.status, HealthStatus::Unhealthy);
    assert!(
        degraded
            .message
            .contains("cache backend 'redis' health check failed")
    );
    assert_eq!(
        degraded
            .detail("active_backend")
            .and_then(HealthComponentDetailValue::as_text),
        Some("redis")
    );
}

#[tokio::test]
async fn cache_component_uses_the_same_normalized_backend_as_factory() {
    let config = CacheConfig {
        backend: " ReDiS ".to_string(),
        endpoint: "redis://example.com:6379/0".into(),
        default_ttl: 60,
    };

    let report = check_cache_component(&config, &FakeCache::new("redis")).await;

    assert_eq!(report.status, HealthStatus::Healthy);
}

#[tokio::test]
async fn cache_health_component_registers_diagnostics_component() {
    let config = CacheConfig::default();
    let cache = Arc::new(FakeCache::new("memory")) as Arc<dyn CacheBackend>;

    let mut registry = aster_forge_runtime::RuntimeComponentRegistry::configured(|registry| {
        aster_forge_runtime::RuntimeComponentBundle::register(
            cache_health_component(config, cache),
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
