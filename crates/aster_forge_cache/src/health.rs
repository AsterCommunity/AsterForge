//! Runtime health checks for cache backends.
//!
//! The backend's own lightweight probe decides: healthy when it passes; unhealthy when it fails.
//! Two failures are degraded instead:
//!
//! - Redis unavailable ([`CacheError::is_unavailable`]) while the cache serves from its local
//!   fallback, when the product built it under
//!   [`CacheBackendFailurePolicy::FallbackToMemory`]: the product said it can run there. Under
//!   [`CacheBackendFailurePolicy::ReturnError`] (several instances sharing Redis) it stays
//!   unhealthy.
//! - GCRA on its fallback because Redis failed its deferred checks
//!   ([`CacheError::GcraChecksFailed`]).

use std::sync::Arc;
use std::time::Duration;

use aster_forge_runtime::{
    HealthCheckOptions, HealthCheckScopes, HealthComponentReport, RuntimeComponentBundle,
    RuntimeComponentBundleRegistration, RuntimeComponentKind, RuntimeComponentRegistry,
    runtime_component,
};

use crate::{CacheBackend, CacheBackendFailurePolicy, CacheError};

/// Stable component name used for cache diagnostics.
pub const CACHE_COMPONENT: &str = "cache";
/// Stable health check name used for cache diagnostics.
pub const CACHE_HEALTH_CHECK: &str = "cache";
/// Default timeout for cache diagnostics checks.
pub const CACHE_HEALTH_CHECK_TIMEOUT: Duration = Duration::from_secs(5);

/// Runtime component that registers the standard cache diagnostics check.
pub struct CacheHealthComponent {
    cache: Arc<dyn CacheBackend>,
    failure_policy: CacheBackendFailurePolicy,
}

impl CacheHealthComponent {
    /// Creates a cache health component for `cache`, built by
    /// [`create_cache`](crate::create_cache) under `failure_policy`.
    pub fn new(cache: Arc<dyn CacheBackend>, failure_policy: CacheBackendFailurePolicy) -> Self {
        Self {
            cache,
            failure_policy,
        }
    }
}

impl RuntimeComponentBundle for CacheHealthComponent {
    fn register(self, registry: &mut RuntimeComponentRegistry) {
        register_cache_health_check(registry, self.cache, self.failure_policy);
    }
}

/// Creates the standard cache diagnostics health component for `cache`, built by
/// [`create_cache`](crate::create_cache) under `failure_policy`.
pub fn cache_health_component(
    cache: Arc<dyn CacheBackend>,
    failure_policy: CacheBackendFailurePolicy,
) -> RuntimeComponentBundleRegistration<CacheHealthComponent> {
    runtime_component(CacheHealthComponent::new(cache, failure_policy))
}

/// Registers cache diagnostics health checks.
fn register_cache_health_check(
    registry: &mut RuntimeComponentRegistry,
    cache: Arc<dyn CacheBackend>,
    failure_policy: CacheBackendFailurePolicy,
) {
    registry.component_health_with_options(
        CACHE_COMPONENT,
        RuntimeComponentKind::Cache,
        CACHE_HEALTH_CHECK,
        cache_health_options(),
        move || {
            let cache = cache.clone();
            async move { check_cache_component(cache.as_ref(), failure_policy).await }
        },
    );
}

/// Returns the standard cache health check options.
#[must_use]
pub fn cache_health_options() -> HealthCheckOptions {
    HealthCheckOptions::optional(Some(CACHE_HEALTH_CHECK_TIMEOUT))
        .with_scopes(HealthCheckScopes::diagnostics())
}

/// Runs the standard cache backend health check on `cache`, built by
/// [`create_cache`](crate::create_cache) under `failure_policy` (see the module docs).
pub async fn check_cache_component(
    cache: &dyn CacheBackend,
    failure_policy: CacheBackendFailurePolicy,
) -> HealthComponentReport {
    let backend = cache.backend_name();
    match cache.health_check().await {
        Ok(()) => {
            aster_forge_logging::trace!(backend, "cache health check succeeded");
            HealthComponentReport::healthy(CACHE_HEALTH_CHECK, "cache health check succeeded")
                .with_detail("active_backend", backend)
        }
        Err(error)
            if error.is_unavailable()
                && failure_policy == CacheBackendFailurePolicy::FallbackToMemory =>
        {
            aster_forge_logging::debug!(
                backend,
                error = &error as &dyn std::error::Error,
                "cache is serving from its local fallback"
            );
            HealthComponentReport::degraded(
                CACHE_HEALTH_CHECK,
                format!("cache backend '{backend}' is serving from its local fallback: {error}"),
            )
            .with_detail("active_backend", backend)
            .with_detail("fallback", "local")
        }
        Err(error @ CacheError::GcraChecksFailed(_)) => {
            aster_forge_logging::debug!(
                backend,
                error = &error as &dyn std::error::Error,
                "GCRA rate limits are on their fallback"
            );
            HealthComponentReport::degraded(
                CACHE_HEALTH_CHECK,
                format!("cache backend '{backend}': {error}"),
            )
            .with_detail("active_backend", backend)
            .with_detail("gcra", "fallback")
        }
        Err(error) => {
            aster_forge_logging::debug!(
                backend,
                error = &error as &dyn std::error::Error,
                "cache health check failed"
            );
            HealthComponentReport::unhealthy(
                CACHE_HEALTH_CHECK,
                format!("cache backend '{backend}' health check failed: {error}"),
            )
            .with_detail("active_backend", backend)
        }
    }
}

#[cfg(test)]
mod tests;
