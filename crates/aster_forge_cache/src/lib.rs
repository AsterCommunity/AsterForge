//! Shared cache abstractions and backend constructors for Aster services.
//!
//! The public API is byte-oriented so cache backends can remain object-safe and easy to wrap in
//! `Arc<dyn CacheBackend>`. JSON convenience methods are provided as an extension trait for common
//! application values, while concrete memory and Redis implementations live behind feature-gated
//! modules.
//!
//! Entries that must be invalidated together belong to a [`CacheGroup`]: one
//! [`CacheBackend::invalidate_group`] call invalidates all of them, at a cost independent of their
//! number, and a [`GroupFill`] keeps a value loaded before a change from being cached after it.
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::unreachable,
        clippy::expect_used,
        clippy::panic,
        clippy::unimplemented,
        clippy::todo
    )
)]

use std::borrow::Cow;

mod backend;
mod group;
#[cfg(feature = "runtime-component")]
mod health;
mod metrics;
mod rate;

#[cfg(feature = "memory")]
pub use backend::create_cache;
#[cfg(feature = "memory")]
pub use backend::memory::MemoryCache;
#[cfg(feature = "redis")]
pub use backend::redis::RedisCache;
pub use backend::{CacheBackend, CacheExt, CacheScope, MAX_COUNTER_VALUE, parse_counter};

pub use group::{CacheGroup, GroupFill, GroupLookup};
#[cfg(feature = "runtime-component")]
pub use health::{
    CACHE_COMPONENT, CACHE_HEALTH_CHECK, CACHE_HEALTH_CHECK_TIMEOUT, CacheHealthComponent,
    cache_health_component, cache_health_options, check_cache_component,
};
pub use metrics::{CacheEvent, CacheMetrics, CacheMetricsRecorder, GcraEvent, RedisCircuitReason};
pub use rate::gcra::{
    DEFAULT_GCRA_BUCKET_CAPACITY, GcraDecision, GcraError, GcraFallback, GcraLimit, GcraLimitError,
    GcraOutcome, GcraRefusal, GcraSource, MAX_GCRA_KEY_BYTES, MAX_GCRA_SPAN,
};
pub use rate::limiter::{
    GcraLimitConfig, GcraLimiter, GcraReady, GcraStartupError, RedisEvictionPolicy,
};

/// Result type returned by cache operations.
pub type Result<T> = std::result::Result<T, CacheError>;

/// Errors returned by cache construction and health checks. `Display` is fixed text: it never
/// shows a configuration value, a URL or Redis's own text, and a Redis failure is a
/// [`RedisDriverError`](aster_forge_redis::RedisDriverError) source that prints only its kind.
#[derive(Debug, thiserror::Error)]
pub enum CacheError {
    /// The cache configuration was refused before any backend was built.
    #[error("invalid cache configuration: {field} {problem}")]
    InvalidConfiguration {
        /// The configuration field, for example `backend`.
        field: &'static str,
        /// Why it was refused.
        problem: CacheConfigProblem,
    },
    /// Redis is temporarily unavailable and the local fallback circuit is open.
    #[error("redis cache is in fallback mode for another {remaining_ms}ms")]
    RedisFallbackMode {
        /// Remaining fallback-circuit duration in milliseconds.
        remaining_ms: u128,
    },
    /// The Redis endpoint could not be turned into a connection: an invalid URL or credentials,
    /// a TLS endpoint without a Redis TLS backend
    /// ([`RedisClientError::Tls`](aster_forge_redis::RedisClientError::Tls)),
    /// or a failed first connection.
    #[cfg(feature = "redis")]
    #[error("redis cache endpoint could not be opened")]
    RedisClient(#[source] aster_forge_redis::RedisClientError),
    /// Redis answered the health check with an error. Whether it means an outage is
    /// [`RedisDriverError::is_unavailable`](aster_forge_redis::RedisDriverError::is_unavailable).
    #[cfg(feature = "redis")]
    #[error("redis cache health check failed")]
    RedisHealthCheck(#[source] aster_forge_redis::RedisDriverError),
    /// Redis health check timed out.
    #[error("redis cache health check timed out after {timeout_ms}ms")]
    RedisHealthCheckTimeout {
        /// Health-check timeout in milliseconds.
        timeout_ms: u128,
    },
    /// Redis answers, but failed GCRA's checks after they were deferred at startup (Redis was
    /// unreachable then): GCRA rate limits stay on each call's fallback until it passes them.
    /// The source says which check failed.
    #[error("redis failed the GCRA checks; GCRA rate limits are on their fallback")]
    GcraChecksFailed(#[source] GcraStartupError),
}

/// Why [`CacheError::InvalidConfiguration`] refused a field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CacheConfigProblem {
    /// The backend name is neither `memory` nor `redis`.
    #[error("names an unknown backend")]
    UnknownBackend,
    /// The backend exists, but this build was compiled without the feature it needs.
    #[error("names a backend this build lacks (enable the `{feature}` feature)")]
    BackendNotCompiled {
        /// The `aster_forge_cache` feature to enable.
        feature: &'static str,
    },
}

impl CacheError {
    /// Whether the error says the cache backend is unavailable (Redis unreachable or in a
    /// transient state), as opposed to a configuration error that fails the same way on every
    /// attempt: an invalid configuration, endpoint or URL, a TLS endpoint without a TLS backend,
    /// a TLS handshake the client refuses (an untrusted or mismatched certificate, a `rediss://`
    /// endpoint that answers in plaintext), or a Redis error waiting cannot fix (failed
    /// authentication, a refused command). Only an
    /// unavailable backend may fall back ([`CacheBackendFailurePolicy::FallbackToMemory`]).
    ///
    /// The Redis cases follow
    /// [`RedisDriverError::is_unavailable`](aster_forge_redis::RedisDriverError::is_unavailable),
    /// the one Redis unavailability check; a health-check timeout and an open fallback circuit
    /// are unavailability by definition.
    #[must_use]
    pub fn is_unavailable(&self) -> bool {
        match self {
            Self::InvalidConfiguration { .. } | Self::GcraChecksFailed(_) => false,
            Self::RedisFallbackMode { .. } | Self::RedisHealthCheckTimeout { .. } => true,
            #[cfg(feature = "redis")]
            Self::RedisClient(error) => match error {
                aster_forge_redis::RedisClientError::InvalidEndpoint(_)
                | aster_forge_redis::RedisClientError::InvalidUrl(_)
                | aster_forge_redis::RedisClientError::Tls(_) => false,
                aster_forge_redis::RedisClientError::Connect(driver) => driver.is_unavailable(),
            },
            #[cfg(feature = "redis")]
            Self::RedisHealthCheck(driver) => driver.is_unavailable(),
        }
    }
}

#[cfg(feature = "redis")]
impl From<aster_forge_redis::RedisClientError> for CacheError {
    fn from(value: aster_forge_redis::RedisClientError) -> Self {
        Self::RedisClient(value)
    }
}

const DEFAULT_CACHE_BACKEND: &str = "memory";
const DEFAULT_CACHE_TTL_SECS: u64 = 3600;

/// Cache backend endpoint input.
///
/// Either form is a normal configuration: a complete URL as one string, or a base URL plus raw
/// credentials that Forge injects safely (no percent-encoding by hand).
#[derive(Clone, serde::Deserialize, serde::Serialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum CacheEndpoint {
    /// A complete backend URL, credentials percent-encoded in it.
    Url(String),
    /// A base URL without userinfo plus raw credentials.
    Credentials {
        /// Absolute Redis URL without username or password.
        base_url: String,
        /// Raw Redis ACL username.
        #[serde(default, skip_serializing)]
        username: Option<String>,
        /// Raw Redis password.
        #[serde(default, skip_serializing)]
        password: Option<String>,
    },
}

impl CacheEndpoint {
    /// Creates a complete-URL endpoint.
    pub fn url(url: impl Into<String>) -> Self {
        Self::Url(url.into())
    }

    /// Creates a base URL plus raw credentials endpoint.
    pub fn credentials(
        base_url: impl Into<String>,
        username: Option<String>,
        password: Option<String>,
    ) -> Self {
        Self::Credentials {
            base_url: base_url.into(),
            username,
            password,
        }
    }
}

impl Default for CacheEndpoint {
    fn default() -> Self {
        Self::Url(String::new())
    }
}

impl From<String> for CacheEndpoint {
    fn from(url: String) -> Self {
        Self::Url(url)
    }
}

impl From<&str> for CacheEndpoint {
    fn from(url: &str) -> Self {
        Self::Url(url.to_string())
    }
}

impl std::fmt::Debug for CacheEndpoint {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Url(_) => formatter.write_str("CacheEndpoint::Url(<redacted>)"),
            Self::Credentials { .. } => {
                formatter.write_str("CacheEndpoint::Credentials(<redacted>)")
            }
        }
    }
}

/// Configuration used to construct a cache backend.
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize, PartialEq, Eq)]
pub struct CacheConfig {
    /// Backend name. Currently `memory` and `redis` are recognized.
    #[serde(default = "CacheConfig::default_backend")]
    pub backend: String,
    /// Backend endpoint. Redis uses a Redis connection URL.
    // TODO(1.0): `redis_url` is the field's pre-Forge name, kept so old `[cache]` sections still
    // load; remove when every product's shipped configuration and documentation uses `endpoint`
    // (#399).
    #[serde(default, alias = "redis_url")]
    pub endpoint: CacheEndpoint,
    /// Default time-to-live, in seconds, for entries that do not specify an explicit TTL.
    #[serde(default = "CacheConfig::default_ttl")]
    pub default_ttl: u64,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            backend: Self::default_backend(),
            endpoint: CacheEndpoint::default(),
            default_ttl: Self::default_ttl(),
        }
    }
}

/// Controls how [`create_cache`] handles a configured backend that is unavailable at
/// startup, such as an unreachable Redis ([`CacheError::is_unavailable`]). A configuration error
/// is returned under either policy (#388).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CacheBackendFailurePolicy {
    /// Return the construction error to the caller. [`GcraLimiter::new`] also refuses to start
    /// when Redis is unavailable for its checks.
    ReturnError,
    /// Start the Redis cache anyway, with its fallback circuit open: it serves from its local
    /// memory fallback, logged and counted ([`CacheEvent::StartedOnLocalFallback`]), and
    /// reconnects by itself when Redis answers, as after a runtime outage. Nothing waits for a
    /// restart. A configuration error is still returned.
    ///
    /// [`GcraLimiter::new`] then defers its checks until Redis answers; GCRA acquisitions use
    /// their [`GcraFallback`] until the checks pass ([`GcraEvent::ChecksDeferred`]). A Redis that
    /// answers but fails them is refused at startup when it answers then, and otherwise keeps
    /// GCRA on the fallback, logged, counted ([`GcraEvent::LateChecksFailed`]) and reported by
    /// the health check ([`CacheError::GcraChecksFailed`]), until it passes them.
    #[default]
    FallbackToMemory,
}

impl CacheConfig {
    fn default_backend() -> String {
        DEFAULT_CACHE_BACKEND.to_string()
    }

    const fn default_ttl() -> u64 {
        DEFAULT_CACHE_TTL_SECS
    }

    /// Returns the normalized backend name used by construction, validation, and health checks.
    #[must_use]
    pub fn normalized_backend(&self) -> Cow<'_, str> {
        let backend = self.backend.trim();
        if backend.eq_ignore_ascii_case("memory") {
            Cow::Borrowed("memory")
        } else if backend.eq_ignore_ascii_case("redis") {
            Cow::Borrowed("redis")
        } else if backend.bytes().all(|byte| !byte.is_ascii_uppercase()) {
            Cow::Borrowed(backend)
        } else {
            Cow::Owned(backend.to_ascii_lowercase())
        }
    }
}

impl aster_forge_config::ValidatableConfig for CacheConfig {
    fn validate(&self) -> aster_forge_config::Result<()> {
        use aster_forge_config::{ConfigCoreError, ConfigSettingProblem};

        const ENDPOINT_REQUIRED: ConfigSettingProblem =
            ConfigSettingProblem::RequiredForBackend { backend: "redis" };
        let (field, problem) = match self.normalized_backend().as_ref() {
            "memory" => return Ok(()),
            "redis" => match &self.endpoint {
                CacheEndpoint::Url(endpoint) if endpoint.trim().is_empty() => {
                    ("cache.endpoint", ENDPOINT_REQUIRED)
                }
                CacheEndpoint::Credentials { base_url, .. } if base_url.trim().is_empty() => {
                    ("cache.endpoint.base_url", ENDPOINT_REQUIRED)
                }
                _ => return Ok(()),
            },
            _ => ("cache.backend", ConfigSettingProblem::Unsupported),
        };
        Err(ConfigCoreError::InvalidSetting { field, problem })
    }
}

/// The host of a Redis endpoint, for the `endpoint_host` log field: the URL's host alone, without
/// userinfo, port, path or query (an IPv6 host keeps its brackets). `None` when the URL names no
/// host (a malformed URL, a Unix socket path).
#[cfg(feature = "redis")]
fn redis_endpoint_host(endpoint: &CacheEndpoint) -> Option<&str> {
    let url = match endpoint {
        CacheEndpoint::Url(url) => url,
        CacheEndpoint::Credentials { base_url, .. } => base_url,
    };
    let (_scheme, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = match host_port.find(']') {
        Some(end) if host_port.starts_with('[') => &host_port[..=end],
        _ => host_port.split(':').next().unwrap_or_default(),
    };
    (!host.is_empty()).then_some(host)
}

#[cfg(test)]
mod tests;
