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
mod tests;
