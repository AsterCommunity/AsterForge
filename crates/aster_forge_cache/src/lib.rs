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
#[cfg(feature = "memory")]
mod memory;
mod metrics;
#[cfg(any(feature = "redis", feature = "redis-native-tls"))]
mod redis_cache;
#[cfg(feature = "memory")]
mod reservation;

use async_trait::async_trait;
use serde::{Serialize, de::DeserializeOwned};
use std::borrow::Cow;
#[cfg(feature = "memory")]
use std::sync::Arc;

pub use gcra::{
    DEFAULT_GCRA_BUCKET_CAPACITY, GcraClock, GcraDecision, GcraError, GcraEvictionPolicy,
    GcraFallback, GcraLimit, GcraLimitError, GcraOutcome, GcraRefusal, GcraSource,
    MAX_GCRA_KEY_BYTES, MAX_GCRA_SPAN, SystemGcraClock,
};
#[cfg(feature = "runtime-component")]
pub use health::{
    CACHE_COMPONENT, CACHE_HEALTH_CHECK, CACHE_HEALTH_CHECK_TIMEOUT, CacheHealthComponent,
    cache_health_component, cache_health_options, check_cache_component,
};
#[cfg(feature = "memory")]
pub use memory::MemoryCache;
pub use metrics::{CacheMetrics, CacheMetricsRecorder, GcraEvent};
#[cfg(any(feature = "redis", feature = "redis-native-tls"))]
pub use redis_cache::RedisCache;

/// Result type returned by cache operations.
pub type Result<T> = std::result::Result<T, CacheError>;

/// Errors returned by cache construction and health checks.
#[derive(Debug, thiserror::Error)]
pub enum CacheError {
    /// Cache backend configuration is invalid or unsupported.
    #[error("invalid cache configuration: {0}")]
    InvalidConfiguration(String),
    /// Redis could not be reached or initialized.
    #[error("redis cache connection: {0}")]
    RedisConnection(String),
    /// Redis is temporarily unavailable and the local fallback circuit is open.
    #[error("redis cache is in fallback mode for another {remaining_ms}ms")]
    RedisFallbackMode {
        /// Remaining fallback-circuit duration in milliseconds.
        remaining_ms: u128,
    },
    /// Redis health check returned an error.
    #[error("redis cache health check: {0}")]
    RedisHealthCheck(String),
    /// Redis health check timed out.
    #[error("redis cache health check timed out after {timeout_ms}ms")]
    RedisHealthCheckTimeout {
        /// Health-check timeout in milliseconds.
        timeout_ms: u128,
    },
    /// The Redis server is older than the cache requires (`gcra_acquire` reads `TIME` inside a
    /// script that writes, which needs Redis 5.0 or later).
    #[error(
        "redis cache requires Redis {required} or later, but the server reports {found}; upgrade Redis"
    )]
    RedisVersionUnsupported {
        /// The version the server reported.
        found: String,
        /// The minimum version.
        required: &'static str,
    },
    /// `INFO server` answered without a `redis_version` the cache can read. (A refused `INFO`,
    /// for instance one an ACL forbids, is [`CacheError::RedisStartupCheckRefused`].)
    #[error(
        "redis cache could not read the Redis version from INFO server; it requires Redis \
         {required} or later"
    )]
    RedisVersionUnknown {
        /// The minimum version.
        required: &'static str,
    },
    /// [`GcraEvictionPolicy::RequireNoEviction`] was chosen, but Redis may evict GCRA buckets.
    #[error(
        "redis cache refuses to start: GcraEvictionPolicy::RequireNoEviction needs Redis to keep \
         GCRA buckets until they expire (maxmemory 0 or maxmemory-policy noeviction), but INFO \
         memory reports maxmemory {maxmemory} with maxmemory-policy {policy}; set \
         maxmemory-policy noeviction (or maxmemory 0), use a Redis that does not evict for \
         security limits, or construct the cache with GcraEvictionPolicy::AcceptEvictionRisk"
    )]
    RedisEvictionUnsafe {
        /// `maxmemory` as reported, in bytes.
        maxmemory: u64,
        /// `maxmemory_policy` as reported.
        policy: String,
    },
    /// [`GcraEvictionPolicy::RequireNoEviction`] was chosen, but `INFO memory` has no readable
    /// value for a field the check needs.
    #[error(
        "redis cache refuses to start: GcraEvictionPolicy::RequireNoEviction needs {field} from \
         INFO memory to confirm Redis does not evict GCRA buckets, but it is missing or \
         unreadable"
    )]
    RedisEvictionUnknown {
        /// The `INFO memory` field: `maxmemory` or `maxmemory_policy`.
        field: &'static str,
    },
    /// Redis refused a command a startup check needs, with an error that is not an outage (for
    /// instance an ACL `NOPERM`). An unreachable or transient Redis is
    /// [`CacheError::RedisConnection`] instead.
    #[error(
        "redis cache refuses to start: Redis refused {command}, which the startup checks need: \
         {error}; allow it for the cache's Redis user"
    )]
    RedisStartupCheckRefused {
        /// The command: `INFO server` or `INFO memory`.
        command: &'static str,
        /// Redis's error.
        error: String,
    },
}

#[cfg(any(feature = "redis", feature = "redis-native-tls"))]
impl From<redis::RedisError> for CacheError {
    fn from(value: redis::RedisError) -> Self {
        Self::RedisConnection(value.to_string())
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

/// Controls how cache construction handles a requested backend that cannot be created.
///
/// Startup configuration errors fail construction under either policy, since falling back would
/// bypass the check: a Redis older than 5.0 ([`CacheError::RedisVersionUnsupported`],
/// [`CacheError::RedisVersionUnknown`]) and an evicting Redis under
/// [`GcraEvictionPolicy::RequireNoEviction`] ([`CacheError::RedisEvictionUnsafe`],
/// [`CacheError::RedisEvictionUnknown`]), and a startup check Redis refuses outright
/// ([`CacheError::RedisStartupCheckRefused`], for instance an ACL denying `INFO`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CacheBackendFailurePolicy {
    /// Return the construction error to the caller.
    ReturnError,
    /// Preserve the compatibility behavior by constructing a memory cache (for instance when
    /// Redis is unreachable at startup), except for the startup configuration errors above.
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
        match self.normalized_backend().as_ref() {
            "memory" => Ok(()),
            "redis" => match &self.endpoint {
                CacheEndpoint::Url(endpoint) if endpoint.trim().is_empty() => {
                    Err(aster_forge_config::ConfigCoreError::invalid_value(
                        "cache.endpoint is required when cache.backend is redis",
                    ))
                }
                CacheEndpoint::Credentials { base_url, .. } if base_url.trim().is_empty() => {
                    Err(aster_forge_config::ConfigCoreError::invalid_value(
                        "cache.endpoint base_url is required when cache.backend is redis",
                    ))
                }
                _ => Ok(()),
            },
            backend => Err(aster_forge_config::ConfigCoreError::invalid_value(format!(
                "unsupported cache.backend '{backend}'"
            ))),
        }
    }
}

#[cfg(any(feature = "redis", feature = "redis-native-tls"))]
fn redis_backend_target_url(endpoint: &str) -> String {
    let Some((scheme, rest)) = endpoint.split_once("://") else {
        return "configured".to_string();
    };

    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = authority.rsplit('@').next().unwrap_or(authority);
    if host.is_empty() {
        format!("{scheme}://configured")
    } else {
        format!("{scheme}://{host}")
    }
}

#[cfg(any(feature = "redis", feature = "redis-native-tls"))]
fn redis_backend_target(endpoint: &CacheEndpoint) -> String {
    match endpoint {
        CacheEndpoint::Url(url) => redis_backend_target_url(url),
        CacheEndpoint::Credentials { base_url, .. } => redis_backend_target_url(base_url),
    }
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

/// Object-safe cache backend trait that exposes a common byte-oriented API.
#[async_trait]
pub trait CacheBackend: Send + Sync {
    /// Returns the stable backend name.
    fn backend_name(&self) -> &'static str;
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
    /// Atomically takes one attempt from the GCRA bucket ("leaky bucket as a meter") named
    /// `key`.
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
    ///   taking their lock, so a time is never stale.
    /// - **Bounded state.** A bucket is dropped once the bucket would be full again. The memory
    ///   backend keeps at most its capacity of live buckets (default
    ///   [`DEFAULT_GCRA_BUCKET_CAPACITY`]) and never evicts a live one (that would hand out a
    ///   fresh budget): a new bucket beyond it is [`GcraRefusal::CapacityExhausted`], logged and
    ///   counted.
    /// - **Redis eviction.** The limit holds on Redis only while Redis keeps the bucket until
    ///   it expires (`maxmemory 0`, or `maxmemory-policy noeviction`): an evicted bucket starts
    ///   full again, admitting up to `B` extra attempts, and no fallback applies because Redis
    ///   answered. The product chooses at construction, with no default, whether an evicting
    ///   Redis refuses to start or is accepted with a warning; see [`GcraEvictionPolicy`].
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
        key: &str,
        limit: GcraLimit,
        clock: &dyn GcraClock,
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

/// Creates a cache backend with an explicit construction-failure policy. `gcra_eviction` applies
/// to a Redis backend (see [`GcraEvictionPolicy`]); a memory backend has no eviction of live
/// buckets.
///
/// # Errors
///
/// Returns [`CacheError`] when the requested backend is unsupported or Redis initialization fails
/// (including a [`GcraEvictionPolicy::RequireNoEviction`] check) and
/// [`CacheBackendFailurePolicy::ReturnError`] is selected.
#[cfg(feature = "memory")]
#[cfg_attr(
    not(any(feature = "redis", feature = "redis-native-tls")),
    expect(
        clippy::unused_async,
        reason = "The Redis feature awaits connection setup; keep one factory API across feature sets."
    )
)]
pub async fn create_cache_with_policy(
    config: &CacheConfig,
    failure_policy: CacheBackendFailurePolicy,
    metrics: CacheMetrics,
    #[cfg_attr(
        not(any(feature = "redis", feature = "redis-native-tls")),
        expect(
            unused_variables,
            reason = "Only the Redis backend reads it; keep one factory API across feature sets."
        )
    )]
    gcra_eviction: GcraEvictionPolicy,
) -> Result<Arc<dyn CacheBackend>> {
    match config.normalized_backend().as_ref() {
        #[cfg(any(feature = "redis", feature = "redis-native-tls"))]
        "redis" => {
            match redis_cache::RedisCache::from_endpoint(
                &config.endpoint,
                config.default_ttl,
                metrics.clone(),
                gcra_eviction,
            )
            .await
            {
                Ok(cache) => {
                    tracing::info!(
                        target = %redis_backend_target(&config.endpoint),
                        "cache backend: redis"
                    );
                    Ok(Arc::new(cache))
                }
                Err(error) => handle_cache_backend_failure(config, failure_policy, error, metrics),
            }
        }
        "memory" => {
            tracing::info!("cache backend: memory (ttl={}s)", config.default_ttl);
            Ok(create_memory_cache(config.default_ttl, metrics))
        }
        backend => handle_cache_backend_failure(
            config,
            failure_policy,
            CacheError::InvalidConfiguration(format!("unsupported cache backend '{backend}'")),
            metrics,
        ),
    }
}

#[cfg(feature = "memory")]
fn handle_cache_backend_failure(
    config: &CacheConfig,
    failure_policy: CacheBackendFailurePolicy,
    error: CacheError,
    metrics: CacheMetrics,
) -> Result<Arc<dyn CacheBackend>> {
    match (failure_policy, error) {
        // Fail fast whatever the policy: these are the deployment's configuration, and a memory
        // fallback would turn the startup checks off with one flag.
        (
            _,
            error @ (CacheError::RedisVersionUnsupported { .. }
            | CacheError::RedisVersionUnknown { .. }
            | CacheError::RedisEvictionUnsafe { .. }
            | CacheError::RedisEvictionUnknown { .. }
            | CacheError::RedisStartupCheckRefused { .. }),
        )
        | (CacheBackendFailurePolicy::ReturnError, error) => Err(error),
        (CacheBackendFailurePolicy::FallbackToMemory, error) => {
            tracing::warn!(
                error = %error,
                "cache backend construction failed; falling back to memory cache"
            );
            Ok(create_memory_cache(config.default_ttl, metrics))
        }
    }
}

/// Creates a cache backend using the historical memory-fallback behavior
/// ([`CacheBackendFailurePolicy::FallbackToMemory`]).
///
/// Runtime assembly code should prefer [`create_cache_with_policy`] so the availability contract is
/// explicit.
///
/// # Errors
///
/// Returns the startup configuration errors that fail construction under every policy (see
/// [`CacheBackendFailurePolicy`]); every other construction error falls back to memory.
#[cfg(feature = "memory")]
pub async fn create_cache(
    config: &CacheConfig,
    metrics: CacheMetrics,
    gcra_eviction: GcraEvictionPolicy,
) -> Result<Arc<dyn CacheBackend>> {
    create_cache_with_policy(
        config,
        CacheBackendFailurePolicy::FallbackToMemory,
        metrics,
        gcra_eviction,
    )
    .await
}

#[cfg(feature = "memory")]
fn create_memory_cache(default_ttl: u64, metrics: CacheMetrics) -> Arc<dyn CacheBackend> {
    Arc::new(memory::MemoryCache::new(default_ttl, metrics))
}

#[cfg(test)]
mod tests {
    use super::{CacheBackendFailurePolicy, CacheConfig, CacheEndpoint, CacheError};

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
            super::GcraEvictionPolicy::RequireNoEviction,
        )
        .await
        .expect("a memory cache");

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
            super::GcraEvictionPolicy::RequireNoEviction,
        )
        .await
        .expect("a memory cache");

        assert_eq!(cache.backend_name(), "memory");
        cache.health_check().await.expect("memory cache is healthy");
    }

    /// Review regression (remote round 1): the startup configuration errors fail construction
    /// under `FallbackToMemory` too; anything else (Redis unreachable) still falls back.
    #[cfg(feature = "memory")]
    #[test]
    fn startup_configuration_errors_fail_whatever_the_failure_policy() {
        let config = CacheConfig {
            backend: "redis".to_string(),
            ..CacheConfig::default()
        };
        let configuration_errors = || {
            [
                CacheError::RedisVersionUnsupported {
                    found: "4.0.14".to_string(),
                    required: "5.0",
                },
                CacheError::RedisVersionUnknown { required: "5.0" },
                CacheError::RedisEvictionUnsafe {
                    maxmemory: 67_108_864,
                    policy: "allkeys-lru".to_string(),
                },
                CacheError::RedisEvictionUnknown {
                    field: "maxmemory_policy",
                },
                CacheError::RedisStartupCheckRefused {
                    command: "INFO server",
                    error: "NoPerm: User cache has no permissions to run the 'info' command"
                        .to_string(),
                },
            ]
        };
        for policy in [
            CacheBackendFailurePolicy::FallbackToMemory,
            CacheBackendFailurePolicy::ReturnError,
        ] {
            for error in configuration_errors() {
                let expected = error.to_string();
                let Err(returned) = super::handle_cache_backend_failure(
                    &config,
                    policy,
                    error,
                    crate::CacheMetrics::disabled(),
                ) else {
                    panic!("{expected} must fail construction under {policy:?}");
                };
                assert_eq!(returned.to_string(), expected);
            }
        }
        let fallback = super::handle_cache_backend_failure(
            &config,
            CacheBackendFailurePolicy::FallbackToMemory,
            CacheError::RedisConnection("Connection refused (os error 61)".to_string()),
            crate::CacheMetrics::disabled(),
        )
        .expect("an unreachable Redis still falls back under FallbackToMemory");
        assert_eq!(fallback.backend_name(), "memory");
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
            super::GcraEvictionPolicy::RequireNoEviction,
        )
        .await
        else {
            panic!("unknown backend should be returned to explicit callers");
        };

        assert!(
            error
                .to_string()
                .contains("unsupported cache backend 'unknown'")
        );
    }

    #[cfg(any(feature = "redis", feature = "redis-native-tls"))]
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
            super::GcraEvictionPolicy::RequireNoEviction,
        )
        .await
        else {
            panic!("invalid Redis endpoint should be returned to explicit callers");
        };

        assert!(error.to_string().contains("redis cache connection"));
    }

    #[cfg(any(feature = "redis", feature = "redis-native-tls"))]
    #[test]
    fn redis_backend_target_strips_credentials() {
        assert_eq!(
            super::redis_backend_target(&CacheEndpoint::url(
                "redis://user:secret@example.com:6379/0",
            )),
            "redis://example.com:6379"
        );
    }

    #[cfg(any(feature = "redis", feature = "redis-native-tls"))]
    #[test]
    fn redis_backend_target_keeps_host_without_credentials() {
        assert_eq!(
            super::redis_backend_target(&CacheEndpoint::url("rediss://cache.internal:6380/1",)),
            "rediss://cache.internal:6380"
        );
    }

    #[cfg(any(feature = "redis", feature = "redis-native-tls"))]
    #[test]
    fn redis_backend_target_handles_malformed_or_empty_hosts() {
        assert_eq!(
            super::redis_backend_target(&CacheEndpoint::url("not-a-url")),
            "configured"
        );
        assert_eq!(
            super::redis_backend_target(&CacheEndpoint::url("redis:///0")),
            "redis://configured"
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
            CacheError::InvalidConfiguration("bad backend".to_string()).to_string(),
            "invalid cache configuration: bad backend"
        );
        assert_eq!(
            CacheError::RedisConnection("refused".to_string()).to_string(),
            "redis cache connection: refused"
        );
        assert_eq!(
            CacheError::RedisFallbackMode { remaining_ms: 25 }.to_string(),
            "redis cache is in fallback mode for another 25ms"
        );
        assert_eq!(
            CacheError::RedisHealthCheck("PONG missing".to_string()).to_string(),
            "redis cache health check: PONG missing"
        );
        assert_eq!(
            CacheError::RedisHealthCheckTimeout { timeout_ms: 250 }.to_string(),
            "redis cache health check timed out after 250ms"
        );
    }
}
