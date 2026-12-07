//! Shared cache abstractions and backend constructors for Aster services.
//!
//! The public API is byte-oriented so cache backends can remain object-safe and easy to wrap in
//! `Arc<dyn CacheBackend>`. JSON convenience methods are provided as an extension trait for common
//! application values, while concrete memory and Redis implementations live behind feature-gated
//! modules.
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

#[cfg(feature = "bloom")]
pub mod bloom;
mod gcra;
#[cfg(feature = "runtime-component")]
mod health;
mod limiter;
#[cfg(feature = "memory")]
mod memory;
mod metrics;
#[cfg(feature = "redis")]
mod redis_cache;
#[cfg(feature = "memory")]
mod reservation;

use async_trait::async_trait;
use serde::{Serialize, de::DeserializeOwned};
use std::borrow::Cow;
#[cfg(feature = "memory")]
use std::sync::Arc;

pub use gcra::{
    DEFAULT_GCRA_BUCKET_CAPACITY, GcraDecision, GcraError, GcraFallback, GcraLimit, GcraLimitError,
    GcraOutcome, GcraRefusal, GcraSource, MAX_GCRA_KEY_BYTES, MAX_GCRA_SPAN,
};
#[cfg(feature = "runtime-component")]
pub use health::{
    CACHE_COMPONENT, CACHE_HEALTH_CHECK, CACHE_HEALTH_CHECK_TIMEOUT, CacheHealthComponent,
    cache_health_component, cache_health_options, check_cache_component,
};
pub use limiter::{GcraLimitConfig, GcraLimiter, GcraReady, GcraStartupError, RedisEvictionPolicy};
#[cfg(feature = "memory")]
pub use memory::MemoryCache;
pub use metrics::{CacheEvent, CacheMetrics, CacheMetricsRecorder, GcraEvent, RedisCircuitReason};
#[cfg(feature = "redis")]
pub use redis_cache::RedisCache;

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
/// The untagged representation preserves the existing string configuration while allowing a
/// structured base URL plus raw credentials.
#[derive(Clone, serde::Deserialize, serde::Serialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum CacheEndpoint {
    /// A complete backend URL. Existing percent-encoded Redis URLs use this mode.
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

/// Controls how cache construction handles a requested backend that cannot be created, such as
/// a Redis that is unreachable at startup. Cache construction runs no GCRA checks; those belong
/// to [`GcraLimiter::new`], which fails whatever this policy says.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CacheBackendFailurePolicy {
    /// Return the construction error to the caller.
    ReturnError,
    /// Construct a memory cache instead, logged and counted
    /// ([`CacheEvent::StartupFellBackToMemory`]).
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

/// Largest value [`CacheBackend::increment`] can store: Redis integers are signed 64-bit.
pub const MAX_COUNTER_VALUE: u64 = u64::MAX >> 1;

/// Parses a counter written by [`CacheBackend::increment`]: a canonical decimal integer (digits
/// only, no sign and no leading zero) no larger than [`MAX_COUNTER_VALUE`]. This mirrors what
/// Redis `INCRBY` accepts for non-negative values.
#[must_use]
pub fn parse_counter(bytes: &[u8]) -> Option<u64> {
    let canonical = !bytes.is_empty()
        && bytes.iter().all(u8::is_ascii_digit)
        && (bytes.len() == 1 || bytes.first() != Some(&b'0'));
    if !canonical {
        return None;
    }
    std::str::from_utf8(bytes)
        .ok()?
        .parse::<u64>()
        .ok()
        .filter(|value| *value <= MAX_COUNTER_VALUE)
}

/// Which processes see a cache backend's state, as [`CacheBackend::scope`] reports it.
///
/// A consumer that must behave differently on a per-process and a deployment-wide store (the
/// middleware's rate limits enforce one limit across instances only on a shared cache) asks the
/// backend it was given, so the answer follows the backend actually constructed: a Redis
/// configuration that fell back to memory at startup
/// ([`CacheBackendFailurePolicy::FallbackToMemory`]) is [`Process`](Self::Process).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheScope {
    /// The state lives in this process only (the memory backend): every instance has its own.
    Process,
    /// The state lives in a store every instance connected to it shares (Redis), including while
    /// that store is briefly unavailable and the backend serves from its local fallback.
    Shared,
}

impl CacheScope {
    /// The scope as a static `snake_case` string, for the `scope` log field.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Process => "process",
            Self::Shared => "shared",
        }
    }
}

/// Object-safe cache backend trait that exposes a common byte-oriented API.
#[async_trait]
pub trait CacheBackend: Send + Sync {
    /// Returns the stable backend name.
    fn backend_name(&self) -> &'static str;
    /// Which processes see this backend's state: [`CacheScope::Process`] for the memory backend,
    /// [`CacheScope::Shared`] for Redis. It is a property of the backend, not of its current
    /// health.
    ///
    /// Wrappers must forward the call; there is deliberately no default implementation, so a
    /// decorator cannot turn a shared backend into a per-process one (or the reverse) by
    /// accident.
    fn scope(&self) -> CacheScope;
    /// Performs a lightweight backend health check.
    async fn health_check(&self) -> Result<()>;
    /// Reads a raw byte value by key.
    async fn get_bytes(&self, key: &str) -> Option<Vec<u8>>;
    /// Atomically reads and removes a raw byte value by key when supported.
    async fn take_bytes(&self, key: &str) -> Option<Vec<u8>>;
    /// Writes a raw byte value by key with an optional TTL in seconds.
    ///
    /// `None` uses the backend default TTL. A TTL of `0` expires immediately, so the
    /// observable result matches deleting the key (Redis rejects `SETEX 0`; backends
    /// normalize the contract instead of issuing an invalid command).
    async fn set_bytes(&self, key: &str, value: Vec<u8>, ttl_secs: Option<u64>);
    /// Writes a raw byte value only when the key is absent.
    ///
    /// With a TTL of `0` the value expires immediately, so the call reports whether a
    /// live value existed and retains nothing either way.
    async fn set_bytes_if_absent(&self, key: &str, value: Vec<u8>, ttl_secs: Option<u64>) -> bool;
    /// Atomically adds `delta` to the counter stored at `key` and returns the new value.
    ///
    /// Counters are stored as canonical decimal integers (the representation of Redis
    /// `INCRBY`), so [`get_bytes`](Self::get_bytes) reads them the same on every backend.
    ///
    /// - A missing or expired key is created holding `delta`. Concurrent increments of one key
    ///   never lose an update; with a non-zero `delta` each call observes a distinct new value
    ///   (with `delta == 0` concurrent calls may see the same value). The update is atomic with
    ///   respect to the backend's other writes to the key, including
    ///   [`set_bytes_if_absent`](Self::set_bytes_if_absent).
    /// - The TTL applies only when the call creates the key: later increments keep the key's
    ///   expiry, so a counter's window starts at its first increment and is never extended. The
    ///   TTL argument of a call that finds a live counter is ignored, including `Some(0)`.
    ///   `None` uses the backend default TTL. When the call creates the key, a TTL of `0` returns
    ///   the new value but retains nothing, matching [`set_bytes`](Self::set_bytes).
    /// - Values are limited to `0..=i64::MAX` (Redis integers are signed). A `delta` or result
    ///   above [`MAX_COUNTER_VALUE`], an existing value that is not a canonical non-negative
    ///   decimal integer, or a key of another Redis type returns `None` and leaves the key
    ///   unchanged.
    ///
    /// Backends that cannot count atomically return `None`. Wrappers must forward the call;
    /// there is deliberately no default implementation, so a decorator cannot silently drop it.
    async fn increment(&self, key: &str, delta: u64, ttl_secs: Option<u64>) -> Option<u64>;
    /// Runs the backend's GCRA startup checks under the product's `eviction` setting. Called by
    /// [`GcraLimiter::new`], which alone can then call [`gcra_acquire`](Self::gcra_acquire).
    ///
    /// Redis checks the server version (5.0 or later) and its eviction setting; a backend with
    /// nothing to check returns `Ok`; a backend that cannot decide GCRA atomically returns
    /// [`GcraStartupError::Unsupported`].
    ///
    /// # Errors
    ///
    /// A [`GcraStartupError`]: the product refuses to start.
    ///
    /// Wrappers must forward the call; there is deliberately no default implementation, so a
    /// decorator cannot skip the inner backend's checks.
    async fn check_gcra_support(
        &self,
        eviction: RedisEvictionPolicy,
    ) -> std::result::Result<(), GcraStartupError>;
    /// Atomically takes one attempt from the GCRA bucket ("leaky bucket as a meter") named
    /// `key`. Reached through [`GcraLimiter::acquire`]: `ready` proves that
    /// [`check_gcra_support`](Self::check_gcra_support) passed.
    ///
    /// The bucket admits a burst of `limit.burst()` attempts, then one more every
    /// `limit.period()`: over any interval of length `t`, at most `B + t/T` attempts are
    /// admitted, with no window-boundary exception.
    ///
    /// - **Own namespace.** GCRA buckets are not byte-API keys: no `get_bytes`, `set_bytes`,
    ///   `delete`, `take_bytes` or `invalidate_prefix` call can read, write or reset one, on any
    ///   backend. A bucket refills on its own, one attempt per period. (Redis keeps buckets
    ///   under a reserved binary prefix no `&str` key can produce; memory keeps them in a
    ///   separate map.)
    /// - **Atomic.** Reading the bucket, deciding and writing it back is atomic per bucket, so `M`
    ///   concurrent attempts on a full bucket of `B` admit exactly `min(M, B)`. A
    ///   [`GcraDecision::Limited`] or [`GcraDecision::Refused`] attempt changes nothing.
    /// - **Time.** Redis decides with the Redis server's clock (`TIME`, read inside the script),
    ///   so every instance shares one clock; a step of that clock refills early by at most the
    ///   step, or limits more. The memory backend and the Redis fallback read `clock` after
    ///   taking their lock, so a time is never stale; the read happens under that lock, so the
    ///   clock must not call into, or wait on, a GCRA acquisition of the same cache. A backward
    ///   step limits more, and [`GcraDecision::Limited`]'s `retry_after` stays at most one period.
    /// - **Bounded state.** A bucket is dropped once the bucket would be full again. The memory
    ///   backend keeps at most its capacity of live buckets (default
    ///   [`DEFAULT_GCRA_BUCKET_CAPACITY`]) and never evicts a live one (that would hand out a
    ///   fresh budget): a new bucket beyond it is [`GcraRefusal::CapacityExhausted`], logged and
    ///   counted.
    /// - **Redis eviction.** The limit holds on Redis only while Redis keeps the bucket until
    ///   it expires (`maxmemory 0`, or `maxmemory-policy noeviction`): an evicted bucket starts
    ///   full again, admitting up to `B` extra attempts, and no fallback applies because Redis
    ///   answered. The product's [`RedisEvictionPolicy`] decides at startup whether an evicting
    ///   Redis refuses to start (the default) or is accepted with a warning.
    /// - **Outage.** When Redis is unavailable, `fallback` applies (see [`GcraFallback`]); the
    ///   backend logs a warning and reports [`GcraEvent`]s to its [`CacheMetrics`].
    ///
    /// # Errors
    ///
    /// A [`GcraError`] when there is no decision: an over-long key, a clock out of range, a
    /// backend that cannot decide atomically, corrupt stored state, an unavailable store under
    /// [`GcraFallback::Refuse`], or a command error. Treat every error as "not admitted" where
    /// the budget guards credentials.
    ///
    /// Wrappers must forward the call; there is deliberately no default implementation.
    async fn gcra_acquire(
        &self,
        ready: &GcraReady,
        key: &str,
        limit: GcraLimit,
        clock: &dyn aster_forge_utils::time::Clock,
        fallback: GcraFallback,
    ) -> std::result::Result<GcraOutcome, GcraError>;
    /// Removes a key from the cache.
    async fn delete(&self, key: &str);
    /// Removes multiple keys from the cache.
    async fn delete_many(&self, keys: &[String]) {
        for key in keys {
            self.delete(key).await;
        }
    }
    /// Invalidates every key with the given prefix.
    async fn invalidate_prefix(&self, prefix: &str);
}

/// Convenience methods for JSON serialization and deserialization.
pub trait CacheExt {
    /// Reads and deserializes a JSON value from the cache.
    fn get<T: DeserializeOwned + Send>(
        &self,
        key: &str,
    ) -> impl std::future::Future<Output = Option<T>> + Send;

    /// Serializes and writes a JSON value to the cache.
    fn set<T: Serialize + Send + Sync>(
        &self,
        key: &str,
        value: &T,
        ttl_secs: Option<u64>,
    ) -> impl std::future::Future<Output = ()> + Send;

    /// Atomically reads, removes, and deserializes a JSON value from the cache.
    fn take<T: DeserializeOwned + Send>(
        &self,
        key: &str,
    ) -> impl std::future::Future<Output = Option<T>> + Send;
}

impl CacheExt for dyn CacheBackend {
    async fn get<T: DeserializeOwned + Send>(&self, key: &str) -> Option<T> {
        let bytes = self.get_bytes(key).await?;
        serde_json::from_slice(&bytes).ok()
    }

    async fn set<T: Serialize + Send + Sync>(&self, key: &str, value: &T, ttl_secs: Option<u64>) {
        if let Ok(bytes) = serde_json::to_vec(value) {
            self.set_bytes(key, bytes, ttl_secs).await;
        }
    }

    async fn take<T: DeserializeOwned + Send>(&self, key: &str) -> Option<T> {
        let bytes = self.take_bytes(key).await?;
        serde_json::from_slice(&bytes).ok()
    }
}

/// Creates a cache backend with an explicit construction-failure policy.
///
/// # Errors
///
/// Returns [`CacheError`] when the requested backend is unsupported or Redis initialization fails
/// and [`CacheBackendFailurePolicy::ReturnError`] is selected.
#[cfg(feature = "memory")]
pub async fn create_cache_with_policy(
    config: &CacheConfig,
    failure_policy: CacheBackendFailurePolicy,
    metrics: CacheMetrics,
) -> Result<Arc<dyn CacheBackend>> {
    match construct_cache(config, &metrics).await {
        Ok(cache) => Ok(cache),
        Err(error) => match failure_policy {
            CacheBackendFailurePolicy::ReturnError => Err(error),
            CacheBackendFailurePolicy::FallbackToMemory => {
                Ok(fall_back_to_memory(config, &error, metrics))
            }
        },
    }
}

/// Creates a cache backend using the memory-fallback behavior
/// ([`CacheBackendFailurePolicy::FallbackToMemory`]): a construction error builds a memory cache
/// instead, logged and counted ([`CacheEvent::StartupFellBackToMemory`]).
///
/// Runtime assembly code should prefer [`create_cache_with_policy`] so the availability contract is
/// explicit.
#[cfg(feature = "memory")]
pub async fn create_cache(config: &CacheConfig, metrics: CacheMetrics) -> Arc<dyn CacheBackend> {
    match construct_cache(config, &metrics).await {
        Ok(cache) => cache,
        Err(error) => fall_back_to_memory(config, &error, metrics),
    }
}

/// Builds the configured backend, without any fallback.
#[cfg(feature = "memory")]
#[cfg_attr(
    not(feature = "redis"),
    expect(
        clippy::unused_async,
        reason = "The Redis feature awaits connection setup; keep one factory API across feature sets."
    )
)]
async fn construct_cache(
    config: &CacheConfig,
    metrics: &CacheMetrics,
) -> Result<Arc<dyn CacheBackend>> {
    match config.normalized_backend().as_ref() {
        #[cfg(feature = "redis")]
        "redis" => {
            let cache = redis_cache::RedisCache::from_endpoint(
                &config.endpoint,
                config.default_ttl,
                metrics.clone(),
            )
            .await?;
            aster_forge_logging::info!(
                backend = "redis",
                endpoint_host = redis_endpoint_host(&config.endpoint),
                "cache backend selected"
            );
            Ok(Arc::new(cache))
        }
        "memory" => {
            aster_forge_logging::info!(
                backend = "memory",
                default_ttl_ms = config.default_ttl.saturating_mul(1000),
                "cache backend selected"
            );
            Ok(create_memory_cache(config.default_ttl, metrics.clone()))
        }
        #[cfg(not(feature = "redis"))]
        "redis" => Err(CacheError::InvalidConfiguration {
            field: "backend",
            problem: CacheConfigProblem::BackendNotCompiled { feature: "redis" },
        }),
        _ => Err(CacheError::InvalidConfiguration {
            field: "backend",
            problem: CacheConfigProblem::UnknownBackend,
        }),
    }
}

/// The memory cache [`CacheBackendFailurePolicy::FallbackToMemory`] builds, logged and counted.
#[cfg(feature = "memory")]
fn fall_back_to_memory(
    config: &CacheConfig,
    error: &CacheError,
    metrics: CacheMetrics,
) -> Arc<dyn CacheBackend> {
    aster_forge_logging::warn!(
        error = error as &dyn std::error::Error,
        "cache backend construction failed; falling back to memory cache"
    );
    metrics.record(CacheEvent::StartupFellBackToMemory);
    create_memory_cache(config.default_ttl, metrics)
}

#[cfg(feature = "memory")]
fn create_memory_cache(default_ttl: u64, metrics: CacheMetrics) -> Arc<dyn CacheBackend> {
    Arc::new(memory::MemoryCache::new(default_ttl, metrics))
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "memory")]
    use super::CacheBackendFailurePolicy;
    use super::{CacheConfig, CacheEndpoint, CacheError};

    #[test]
    fn counters_parse_only_canonical_non_negative_decimals_up_to_i64_max() {
        use super::{MAX_COUNTER_VALUE, parse_counter};
        assert_eq!(MAX_COUNTER_VALUE, u64::try_from(i64::MAX).unwrap());
        for (bytes, expected) in [
            (b"0".as_slice(), Some(0)),
            (b"1", Some(1)),
            (b"42", Some(42)),
            (b"9223372036854775807", Some(MAX_COUNTER_VALUE)),
            (b"9223372036854775808", None),
            (b"18446744073709551615", None),
            (b"99999999999999999999999", None),
            (b"", None),
            (b"00", None),
            (b"007", None),
            (b"-1", None),
            (b"+1", None),
            (b" 1", None),
            (b"1 ", None),
            (b"1.0", None),
            (b"1e3", None),
            (b"\xd9\xa3", None),
        ] {
            assert_eq!(parse_counter(bytes), expected, "{bytes:?}");
        }
        for value in [0_u64, 1, 9, 10, 99, 100, 12_345, MAX_COUNTER_VALUE - 1] {
            assert_eq!(parse_counter(value.to_string().as_bytes()), Some(value));
        }
    }

    #[test]
    fn cache_config_default_uses_memory_backend() {
        let config = CacheConfig::default();

        assert_eq!(config.backend, "memory");
        assert_eq!(config.endpoint, CacheEndpoint::default());
        assert_eq!(config.default_ttl, 3600);
    }

    #[test]
    fn cache_config_deserializes_missing_fields_with_defaults() {
        let config: CacheConfig =
            serde_json::from_str("{}").expect("empty cache config should use field defaults");

        assert_eq!(config, CacheConfig::default());
    }

    #[test]
    fn cache_config_deserializes_endpoint_field() {
        let config: CacheConfig = serde_json::from_str(
            r#"{"backend":"redis","endpoint":"redis://127.0.0.1/","default_ttl":30}"#,
        )
        .expect("cache config should accept the endpoint field");

        assert_eq!(config.backend, "redis");
        assert_eq!(config.endpoint, CacheEndpoint::url("redis://127.0.0.1/"));
        assert_eq!(config.default_ttl, 30);
    }

    #[test]
    fn cache_config_accepts_legacy_redis_url_alias() {
        let config: CacheConfig = serde_json::from_str(
            r#"{"backend":"redis","redis_url":"redis://127.0.0.1/","default_ttl":30}"#,
        )
        .expect("cache config should accept legacy redis_url config files");

        assert_eq!(config.backend, "redis");
        assert_eq!(config.endpoint, CacheEndpoint::url("redis://127.0.0.1/"));
        assert_eq!(config.default_ttl, 30);
    }

    #[test]
    fn cache_backend_normalization_trims_and_folds_ascii_case() {
        for (backend, expected) in [
            (" memory ", "memory"),
            (" ReDiS ", "redis"),
            (" CUSTOM-BACKEND ", "custom-backend"),
            (" \n\t", ""),
        ] {
            let config = CacheConfig {
                backend: backend.to_string(),
                ..CacheConfig::default()
            };
            assert_eq!(config.normalized_backend(), expected);
        }
    }

    #[cfg(feature = "memory")]
    #[tokio::test]
    async fn create_cache_uses_normalized_memory_backend() {
        let cache = super::create_cache(
            &CacheConfig {
                backend: " MeMoRy ".to_string(),
                ..CacheConfig::default()
            },
            crate::CacheMetrics::disabled(),
        )
        .await;

        assert_eq!(cache.backend_name(), "memory");
    }

    #[cfg(feature = "memory")]
    #[tokio::test]
    async fn create_cache_uses_memory_for_unknown_backend() {
        let cache = super::create_cache(
            &CacheConfig {
                backend: "unknown".to_string(),
                endpoint: "redis://127.0.0.1/".into(),
                default_ttl: 5,
            },
            crate::CacheMetrics::disabled(),
        )
        .await;

        assert_eq!(cache.backend_name(), "memory");
        cache.health_check().await.expect("memory cache is healthy");
    }

    /// Every fallback to memory at construction is counted once, through both entry points;
    /// `ReturnError` counts nothing.
    #[cfg(feature = "memory")]
    #[tokio::test]
    async fn a_fallback_to_memory_at_construction_is_counted_once() {
        use crate::gcra::tests::CountingRecorder;
        let unknown = CacheConfig {
            backend: "unknown".to_string(),
            ..CacheConfig::default()
        };
        let recorder = std::sync::Arc::new(CountingRecorder::default());
        let metrics = || crate::CacheMetrics::new(recorder.clone());
        let others = || std::mem::take(&mut *recorder.others.lock().unwrap());

        let cache = super::create_cache(&unknown, metrics()).await;
        assert_eq!(cache.backend_name(), "memory");
        assert_eq!(others(), [crate::CacheEvent::StartupFellBackToMemory]);

        let cache = super::create_cache_with_policy(
            &unknown,
            CacheBackendFailurePolicy::FallbackToMemory,
            metrics(),
        )
        .await
        .expect("FallbackToMemory builds a memory cache");
        assert_eq!(cache.backend_name(), "memory");
        assert_eq!(others(), [crate::CacheEvent::StartupFellBackToMemory]);

        assert!(
            super::create_cache_with_policy(
                &unknown,
                CacheBackendFailurePolicy::ReturnError,
                metrics()
            )
            .await
            .is_err()
        );
        let memory = CacheConfig::default();
        let _ = super::create_cache(&memory, metrics()).await;
        assert_eq!(others(), [], "a configured memory cache is no fallback");
    }

    #[cfg(feature = "memory")]
    #[tokio::test]
    async fn explicit_error_policy_rejects_unknown_backend() {
        let Err(error) = super::create_cache_with_policy(
            &CacheConfig {
                backend: "unknown".to_string(),
                ..CacheConfig::default()
            },
            CacheBackendFailurePolicy::ReturnError,
            crate::CacheMetrics::disabled(),
        )
        .await
        else {
            panic!("unknown backend should be returned to explicit callers");
        };

        assert!(
            matches!(
                error,
                CacheError::InvalidConfiguration {
                    field: "backend",
                    problem: super::CacheConfigProblem::UnknownBackend,
                }
            ),
            "{error:?}"
        );
        assert_eq!(
            error.to_string(),
            "invalid cache configuration: backend names an unknown backend"
        );
    }

    /// `redis` in a build without the feature names the feature, not an unknown backend.
    #[cfg(all(feature = "memory", not(feature = "redis")))]
    #[tokio::test]
    async fn a_redis_backend_without_the_feature_names_the_feature() {
        let Err(error) = super::create_cache_with_policy(
            &CacheConfig {
                backend: " Redis ".to_string(),
                ..CacheConfig::default()
            },
            CacheBackendFailurePolicy::ReturnError,
            crate::CacheMetrics::disabled(),
        )
        .await
        else {
            panic!("redis without the feature must be refused");
        };
        assert!(
            matches!(
                error,
                CacheError::InvalidConfiguration {
                    field: "backend",
                    problem: super::CacheConfigProblem::BackendNotCompiled { feature: "redis" },
                }
            ),
            "{error:?}"
        );
    }

    #[cfg(feature = "redis")]
    #[tokio::test]
    async fn explicit_error_policy_returns_redis_construction_error() {
        let Err(error) = super::create_cache_with_policy(
            &CacheConfig {
                backend: "redis".to_string(),
                endpoint: "not a redis url".into(),
                default_ttl: 60,
            },
            CacheBackendFailurePolicy::ReturnError,
            crate::CacheMetrics::disabled(),
        )
        .await
        else {
            panic!("invalid Redis endpoint should be returned to explicit callers");
        };

        assert!(
            matches!(
                error,
                CacheError::RedisClient(aster_forge_redis::RedisClientError::InvalidUrl(_))
            ),
            "{error:?}"
        );
        assert_eq!(
            error.to_string(),
            "redis cache endpoint could not be opened"
        );
        let source = std::error::Error::source(&error)
            .and_then(|source| source.downcast_ref::<aster_forge_redis::RedisClientError>())
            .expect("the client error is the source");
        assert!(matches!(
            source,
            aster_forge_redis::RedisClientError::InvalidUrl(_)
        ));
    }

    /// `endpoint_host` is the host alone: no credentials, port, path or query.
    #[cfg(feature = "redis")]
    #[test]
    fn redis_endpoint_host_is_the_host_alone() {
        for (url, host) in [
            (
                "redis://user:secret@example.com:6379/0",
                Some("example.com"),
            ),
            (
                "rediss://cache.internal:6380/1?timeout=1",
                Some("cache.internal"),
            ),
            ("redis://:pass@[::1]:6379", Some("[::1]")),
            ("redis://cache.internal", Some("cache.internal")),
            ("not-a-url", None),
            ("redis:///0", None),
            ("redis+unix:///run/redis.sock", None),
        ] {
            assert_eq!(
                super::redis_endpoint_host(&CacheEndpoint::url(url)),
                host,
                "{url}"
            );
        }
        let credentials = CacheEndpoint::credentials(
            "redis://cache.example/0",
            Some("user".to_owned()),
            Some("secret".to_owned()),
        );
        assert_eq!(
            super::redis_endpoint_host(&credentials),
            Some("cache.example")
        );
    }

    #[test]
    fn cache_config_deserializes_structured_credentials_and_redacts_debug() {
        let raw_username = "cache-user@example.com";
        let raw_password = "cache#[]{}^+=*@:/?%secret";
        let config: CacheConfig = serde_json::from_str(&format!(
            r#"{{"backend":"redis","endpoint":{{"base_url":"redis://cache.example/0","username":"{raw_username}","password":"{raw_password}"}}}}"#,
        ))
        .unwrap();

        assert_eq!(
            config.endpoint,
            CacheEndpoint::credentials(
                "redis://cache.example/0",
                Some(raw_username.to_string()),
                Some(raw_password.to_string()),
            )
        );
        let debug = format!("{config:?}");
        assert!(!debug.contains(raw_username));
        assert!(!debug.contains(raw_password));
        assert!(debug.contains("CacheEndpoint::Credentials(<redacted>)"));

        let serialized = serde_json::to_string(&config).unwrap();
        assert!(serialized.contains("redis://cache.example/0"));
        assert!(!serialized.contains(raw_username));
        assert!(!serialized.contains(raw_password));
        assert!(!serialized.contains("cache%23%5B%5D"));
    }

    #[test]
    fn cache_error_display_messages_are_stable() {
        assert_eq!(
            CacheError::InvalidConfiguration {
                field: "backend",
                problem: super::CacheConfigProblem::BackendNotCompiled { feature: "redis" },
            }
            .to_string(),
            "invalid cache configuration: backend names a backend this build lacks (enable the \
             `redis` feature)"
        );
        assert_eq!(
            CacheError::RedisFallbackMode { remaining_ms: 25 }.to_string(),
            "redis cache is in fallback mode for another 25ms"
        );
        assert_eq!(
            CacheError::RedisHealthCheckTimeout { timeout_ms: 250 }.to_string(),
            "redis cache health check timed out after 250ms"
        );
    }

    /// The health check keeps the driver error as a typed source whose text is only its kind,
    /// even when Redis's reply quotes a key.
    #[cfg(feature = "redis")]
    #[test]
    fn a_health_check_error_keeps_a_safe_driver_source() {
        let error = CacheError::RedisHealthCheck(
            redis::make_extension_error(
                "WRONGTYPE".to_owned(),
                Some("key user:alice@example.com".to_owned()),
            )
            .into(),
        );
        assert_eq!(error.to_string(), "redis cache health check failed");
        let source = std::error::Error::source(&error)
            .and_then(|source| source.downcast_ref::<aster_forge_redis::RedisDriverError>())
            .expect("the driver error is the source");
        assert!(!source.is_unavailable());
        let text = format!("{error} {error:?} {source}");
        assert!(!text.contains("alice"), "{text}");
    }
}
