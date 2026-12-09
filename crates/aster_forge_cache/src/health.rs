//! Runtime health checks for cache backends.
//!
//! Cache construction can intentionally fall back to memory when a configured
//! remote backend is unavailable. The shared health check reports both states:
//! degraded when the active backend differs from static configuration, and
//! unhealthy when the active backend's own lightweight probe fails.

use std::sync::Arc;
use std::time::Duration;

use aster_forge_runtime::{
    HealthCheckOptions, HealthCheckScopes, HealthComponentReport, RuntimeComponentBundle,
    RuntimeComponentBundleRegistration, RuntimeComponentKind, RuntimeComponentRegistry,
    runtime_component,
};

use crate::{CacheBackend, CacheConfig};

/// Stable component name used for cache diagnostics.
pub const CACHE_COMPONENT: &str = "cache";
/// Stable health check name used for cache diagnostics.
pub const CACHE_HEALTH_CHECK: &str = "cache";
/// Default timeout for cache diagnostics checks.
pub const CACHE_HEALTH_CHECK_TIMEOUT: Duration = Duration::from_secs(5);

/// Runtime component that registers the standard cache diagnostics check.
pub struct CacheHealthComponent {
    config: CacheConfig,
    cache: Arc<dyn CacheBackend>,
}

impl CacheHealthComponent {
    /// Creates a cache health component from static configuration and active backend.
    pub fn new(config: CacheConfig, cache: Arc<dyn CacheBackend>) -> Self {
        Self { config, cache }
    }
}

impl RuntimeComponentBundle for CacheHealthComponent {
    fn register(self, registry: &mut RuntimeComponentRegistry) {
        register_cache_health_check(registry, self.config, self.cache);
    }
}

/// Creates the standard cache diagnostics health component.
pub fn cache_health_component(
    config: CacheConfig,
    cache: Arc<dyn CacheBackend>,
) -> RuntimeComponentBundleRegistration<CacheHealthComponent> {
    runtime_component(CacheHealthComponent::new(config, cache))
}

/// Registers cache diagnostics health checks.
fn register_cache_health_check(
    registry: &mut RuntimeComponentRegistry,
    config: CacheConfig,
    cache: Arc<dyn CacheBackend>,
) {
    registry.component_health_with_options(
        CACHE_COMPONENT,
        RuntimeComponentKind::Cache,
        CACHE_HEALTH_CHECK,
        cache_health_options(),
        move || {
            let config = config.clone();
            let cache = cache.clone();
            async move { check_cache_component(&config, cache.as_ref()).await }
        },
    );
}

/// Returns the standard cache health check options.
#[must_use]
pub fn cache_health_options() -> HealthCheckOptions {
    HealthCheckOptions::optional(Some(CACHE_HEALTH_CHECK_TIMEOUT))
        .with_scopes(HealthCheckScopes::diagnostics())
}

/// Runs the standard cache backend health check.
pub async fn check_cache_component(
    config: &CacheConfig,
    cache: &dyn CacheBackend,
) -> HealthComponentReport {
    let configured_backend = config.normalized_backend();
    if configured_backend != cache.backend_name() {
        // `backend` is what the configuration asked for, `fallback` what serves instead; both
        // static, never the configured text.
        let backend = match configured_backend.as_ref() {
            "redis" => "redis",
            "memory" => "memory",
            _ => "unknown",
        };
        aster_forge_logging::debug!(
            backend,
            fallback = cache.backend_name(),
            "cache backend is using fallback"
        );
        return HealthComponentReport::degraded(
            CACHE_HEALTH_CHECK,
            format!(
                "configured cache backend '{}' is using active backend '{}'",
                configured_backend,
                cache.backend_name()
            ),
        )
        .with_detail("configured_backend", configured_backend.into_owned())
        .with_detail("active_backend", cache.backend_name());
    }

    match cache.health_check().await {
        Ok(()) => {
            aster_forge_logging::trace!(
                backend = cache.backend_name(),
                "cache health check succeeded"
            );
            HealthComponentReport::healthy(CACHE_HEALTH_CHECK, "cache health check succeeded")
                .with_detail("active_backend", cache.backend_name())
        }
        Err(error) => {
            aster_forge_logging::debug!(
                backend = cache.backend_name(),
                error = &error as &dyn std::error::Error,
                "cache health check failed"
            );
            HealthComponentReport::unhealthy(
                CACHE_HEALTH_CHECK,
                format!(
                    "cache backend '{}' health check failed: {error}",
                    cache.backend_name()
                ),
            )
            .with_detail("active_backend", cache.backend_name())
        }
    }
}

#[cfg(test)]
mod tests {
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

        async fn lookup_in_group(
            &self,
            _group: &crate::CacheGroup,
            _leaf: &str,
        ) -> crate::GroupLookup {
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
}
