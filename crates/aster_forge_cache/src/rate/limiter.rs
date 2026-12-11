//! The GCRA limiter: the one way to reach [`CacheBackend::gcra_acquire`], and the startup checks
//! GCRA needs.

use std::num::{NonZeroU32, NonZeroU64};
use std::sync::Arc;
use std::time::Duration;

use aster_forge_utils::time::TimeSource;

use crate::{
    CacheBackend, CacheScope, GcraError, GcraFallback, GcraLimit, GcraLimitError, GcraOutcome,
};

/// A GCRA limit as configured: a burst of `burst_size` attempts, then one more every
/// `seconds_per_request`. The same parameters drive the middleware's in-process rate limits.
///
/// Valid by construction: [`GcraLimitConfig::new`] and deserialization both reject a limit whose
/// `burst_size × seconds_per_request` exceeds [`MAX_GCRA_SPAN`](crate::MAX_GCRA_SPAN), so an
/// invalid configuration fails when it loads.
///
/// ```
/// use aster_forge_cache::GcraLimitConfig;
///
/// let limit: GcraLimitConfig =
///     serde_json::from_str(r#"{"seconds_per_request": 60, "burst_size": 5}"#).unwrap();
/// assert_eq!(limit.burst_size().get(), 5);
/// // 2^40 seconds is far beyond 100 years: rejected while loading.
/// assert!(
///     serde_json::from_str::<GcraLimitConfig>(r#"{"seconds_per_request": 1099511627776, "burst_size": 1}"#)
///         .is_err()
/// );
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(try_from = "RawGcraLimitConfig", into = "RawGcraLimitConfig")]
pub struct GcraLimitConfig {
    seconds_per_request: NonZeroU64,
    limit: GcraLimit,
}

/// The serialized shape of [`GcraLimitConfig`].
#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct RawGcraLimitConfig {
    seconds_per_request: NonZeroU64,
    burst_size: NonZeroU32,
}

impl GcraLimitConfig {
    /// A limit of `burst_size` attempts at once, then one more every `seconds_per_request`.
    ///
    /// # Errors
    ///
    /// Returns [`GcraLimitError::SpanTooLong`] when `burst_size × seconds_per_request` exceeds
    /// [`MAX_GCRA_SPAN`](crate::MAX_GCRA_SPAN).
    pub const fn new(
        seconds_per_request: NonZeroU64,
        burst_size: NonZeroU32,
    ) -> Result<Self, GcraLimitError> {
        match GcraLimit::new(Duration::from_secs(seconds_per_request.get()), burst_size) {
            Ok(limit) => Ok(Self {
                seconds_per_request,
                limit,
            }),
            Err(error) => Err(error),
        }
    }

    /// Seconds between attempts once the burst is spent.
    #[must_use]
    pub const fn seconds_per_request(&self) -> NonZeroU64 {
        self.seconds_per_request
    }

    /// Attempts a full bucket admits at once.
    #[must_use]
    pub const fn burst_size(&self) -> NonZeroU32 {
        self.limit.burst()
    }

    /// The limit as [`GcraLimit`].
    #[must_use]
    pub const fn limit(&self) -> GcraLimit {
        self.limit
    }
}

impl From<GcraLimitConfig> for GcraLimit {
    fn from(config: GcraLimitConfig) -> Self {
        config.limit
    }
}

impl TryFrom<RawGcraLimitConfig> for GcraLimitConfig {
    type Error = GcraLimitError;

    fn try_from(raw: RawGcraLimitConfig) -> Result<Self, Self::Error> {
        Self::new(raw.seconds_per_request, raw.burst_size)
    }
}

impl From<GcraLimitConfig> for RawGcraLimitConfig {
    fn from(config: GcraLimitConfig) -> Self {
        Self {
            seconds_per_request: config.seconds_per_request,
            burst_size: config.burst_size(),
        }
    }
}

/// How GCRA treats a Redis that may evict keys: the product's `redis_eviction` setting, a
/// deployment fact checked once by [`GcraLimiter::new`].
///
/// A GCRA limit on Redis holds only while Redis keeps each bucket until it expires. Under an
/// eviction policy (`allkeys-*`, or `volatile-*`, since buckets carry a TTL) and memory pressure,
/// Redis may drop a live bucket; the next attempt finds it full again, which admits up to `B`
/// extra attempts, and no [`GcraFallback`] applies because Redis answered.
///
/// The default is [`RequireNoEviction`](Self::RequireNoEviction): fail fast, so weakening a
/// security limit is a visible configuration change.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RedisEvictionPolicy {
    /// `require_no_eviction` (the default): refuse to start unless `INFO memory` shows Redis does
    /// not evict (`maxmemory:0` or `maxmemory_policy:noeviction`). Anything else, or a missing or
    /// unreadable field, fails with [`GcraStartupError::RedisEvictionUnsafe`] or
    /// [`GcraStartupError::RedisEvictionUnknown`]. The check runs at startup only: keep the
    /// setting in the deployment's Redis configuration.
    #[default]
    RequireNoEviction,
    /// `accept_eviction_risk`: start whatever the eviction setting, for a Redis that is also a
    /// general-purpose cache with eviction. When Redis may evict (or the setting cannot be read),
    /// startup logs one warning with the observed setting, and an evicted bucket may admit up to
    /// `B` extra attempts.
    AcceptEvictionRisk,
}

/// Why [`GcraLimiter::new`] refused to start. Every case is a startup error: fix the deployment
/// or the configuration, there is no fallback. A Redis failure is a
/// [`RedisDriverError`](aster_forge_redis::RedisDriverError) source that prints only its kind and
/// code.
#[derive(Debug, Clone, thiserror::Error)]
pub enum GcraStartupError {
    /// The cache backend cannot decide GCRA acquisitions atomically.
    #[error("the cache backend cannot run GCRA rate limits")]
    Unsupported,
    /// The Redis server is older than GCRA requires (the script reads `TIME` and then writes,
    /// which needs Redis 5.0 or later).
    #[error(
        "GCRA rate limits require Redis {required} or later, but the server reports {found}; upgrade Redis"
    )]
    RedisVersionUnsupported {
        /// The version the server reported.
        found: String,
        /// The minimum version.
        required: &'static str,
    },
    /// `INFO server` answered without a `redis_version` that can be read.
    #[error(
        "GCRA rate limits could not read the Redis version from INFO server; they require Redis \
         {required} or later"
    )]
    RedisVersionUnknown {
        /// The minimum version.
        required: &'static str,
    },
    /// [`RedisEvictionPolicy::RequireNoEviction`] is configured, but Redis may evict buckets.
    #[error(
        "GCRA rate limits refuse to start: redis_eviction = \"require_no_eviction\" needs Redis \
         to keep GCRA buckets until they expire (maxmemory 0 or maxmemory-policy noeviction), but \
         INFO memory reports maxmemory {maxmemory} with maxmemory-policy {policy}; set \
         maxmemory-policy noeviction (or maxmemory 0), use a Redis that does not evict for \
         security limits, or set redis_eviction = \"accept_eviction_risk\""
    )]
    RedisEvictionUnsafe {
        /// `maxmemory` as reported, in bytes.
        maxmemory: u64,
        /// `maxmemory_policy` as reported.
        policy: String,
    },
    /// [`RedisEvictionPolicy::RequireNoEviction`] is configured, but `INFO memory` has no
    /// readable value for a field the check needs.
    #[error(
        "GCRA rate limits refuse to start: redis_eviction = \"require_no_eviction\" needs {field} \
         from INFO memory to confirm Redis does not evict GCRA buckets, but it is missing or \
         unreadable; fix the server, or set redis_eviction = \"accept_eviction_risk\""
    )]
    RedisEvictionUnknown {
        /// The `INFO memory` field: `maxmemory` or `maxmemory_policy`.
        field: &'static str,
    },
    /// Redis refused a command the startup checks need, with an error that is not an outage
    /// (for instance an ACL `NOPERM`).
    #[cfg(feature = "redis")]
    #[error(
        "GCRA rate limits refuse to start: Redis refused {command}, which the startup checks \
         need; allow it for the cache's Redis user"
    )]
    RedisCheckRefused {
        /// The command: `INFO server` or `INFO memory`.
        command: &'static str,
        /// Redis's error.
        #[source]
        error: aster_forge_redis::RedisDriverError,
    },
    /// Redis was unreachable or in a transient state while the startup checks ran.
    #[cfg(feature = "redis")]
    #[error("GCRA rate limits could not run {command} at startup: Redis is unavailable")]
    RedisUnavailable {
        /// The command: `INFO server` or `INFO memory`.
        command: &'static str,
        /// Redis's error.
        #[source]
        error: aster_forge_redis::RedisDriverError,
    },
    /// A startup check command got no answer within the cache's operation timeout.
    #[error(
        "GCRA rate limits could not run {command} at startup: Redis did not answer within \
         {timeout_ms}ms"
    )]
    RedisTimedOut {
        /// The command: `INFO server` or `INFO memory`.
        command: &'static str,
        /// The timeout in milliseconds.
        timeout_ms: u64,
    },
}

/// Proof that [`GcraLimiter::new`] ran the backend's startup checks, required by
/// [`CacheBackend::gcra_acquire`]. Only [`GcraLimiter::new`] constructs one, and it is neither
/// `Clone` nor `Copy`, so a backend that receives `&GcraReady` can forward it but not keep it.
/// It carries the limiter's [`RedisEvictionPolicy`]: the policy is each limiter's own, and a
/// backend whose checks were deferred follows the state of that policy.
#[derive(Debug)]
pub struct GcraReady {
    eviction: RedisEvictionPolicy,
}

impl GcraReady {
    /// The eviction policy of the limiter that holds this proof.
    #[cfg_attr(
        not(feature = "redis"),
        expect(dead_code, reason = "only the Redis backend defers checks per policy")
    )]
    pub(crate) const fn eviction(&self) -> RedisEvictionPolicy {
        self.eviction
    }
}

/// Takes GCRA attempts from a cache whose startup checks passed. Build it once at startup and
/// share clones.
///
/// Cache construction knows nothing about GCRA. A product that uses GCRA builds one
/// [`GcraLimiter`] at startup from its cache and its rate-limit configuration
/// ([`RedisEvictionPolicy`]); [`GcraLimiter::new`] runs the backend's checks once and refuses to
/// start when they fail. The [`GcraReady`] proof it holds is the only way to call
/// [`CacheBackend::gcra_acquire`], so no caller can skip the checks by calling the backend.
///
/// Limits come from configuration as [`GcraLimitConfig`] (seconds per request and burst, the
/// same parameters as the middleware's in-process rate limits), validated when the configuration
/// loads.
///
/// ```
/// # #[cfg(feature = "memory")]
/// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
/// use std::num::{NonZeroU32, NonZeroU64};
/// use std::sync::Arc;
/// use aster_forge_cache::{
///     CacheBackendFailurePolicy, CacheConfig, CacheMetrics, GcraFallback, GcraLimitConfig,
///     GcraLimiter, RedisEvictionPolicy, create_cache,
/// };
/// use aster_forge_utils::time::{SystemClock, TimeSource};
///
/// // The process's one time source, built once at startup (#443).
/// let source: Arc<dyn TimeSource> = Arc::new(SystemClock);
/// let cache = create_cache(
///     &CacheConfig::default(),
///     CacheBackendFailurePolicy::ReturnError,
///     CacheMetrics::disabled(),
/// )
/// .await?;
/// // From the product's `[rate_limit]` configuration.
/// let limiter = GcraLimiter::new(cache, RedisEvictionPolicy::RequireNoEviction, source).await?;
/// let limit = GcraLimitConfig::new(NonZeroU64::new(60).unwrap(), NonZeroU32::new(5).unwrap())?;
/// let outcome = limiter.acquire("second-factor:7f3a9c", limit, GcraFallback::Local).await?;
/// assert!(outcome.is_allowed());
/// # Ok(())
/// # }
/// ```
#[derive(Clone)]
pub struct GcraLimiter {
    cache: Arc<dyn CacheBackend>,
    clock: Arc<dyn TimeSource>,
    ready: Arc<GcraReady>,
}

impl GcraLimiter {
    /// Runs the backend's GCRA startup checks once and returns the limiter, reading `clock`
    /// for the memory backend and the Redis fallback's local buckets (the Redis backend always
    /// uses the server's clock). `clock` is the process's one time source, the same
    /// `Arc<dyn TimeSource>` its `aster_forge_db::clock::Clock` wraps (#443).
    ///
    /// On Redis: the server is Redis 5.0 or later (`INFO server`), and `eviction` is applied to
    /// its eviction setting (`INFO memory`). The memory backend has nothing to check.
    ///
    /// A Redis that answers and fails a check refuses to start. A Redis that does not answer
    /// refuses to start too, unless the cache was built under
    /// [`CacheBackendFailurePolicy::FallbackToMemory`](crate::CacheBackendFailurePolicy::FallbackToMemory):
    /// then the checks wait until Redis answers, every acquisition until they pass uses its
    /// [`GcraFallback`] (as during an outage), and a Redis that fails them once it answers keeps
    /// GCRA on the fallback, logged, counted and reported by the cache's health check, until it
    /// passes them (#614).
    ///
    /// # Errors
    ///
    /// A [`GcraStartupError`]: refuse to start.
    pub async fn new(
        cache: Arc<dyn CacheBackend>,
        eviction: RedisEvictionPolicy,
        clock: Arc<dyn TimeSource>,
    ) -> Result<Self, GcraStartupError> {
        cache.check_gcra_support(eviction).await?;
        Ok(Self {
            cache,
            clock,
            ready: Arc::new(GcraReady { eviction }),
        })
    }

    /// Which processes share this limiter's buckets: the [`CacheBackend::scope`] of the cache it
    /// was built on. On [`CacheScope::Shared`] (Redis) one bucket serves every instance; on
    /// [`CacheScope::Process`] (memory) each instance has its own. While Redis is unavailable,
    /// or its deferred checks have not passed, the [`GcraFallback`] of each acquisition decides.
    #[must_use]
    pub fn scope(&self) -> CacheScope {
        self.cache.scope()
    }

    /// The [`CacheBackend::backend_name`] of the cache it was built on, for the `backend` log
    /// field.
    #[must_use]
    pub fn backend_name(&self) -> &'static str {
        self.cache.backend_name()
    }

    /// Takes one attempt from the bucket `key` (see [`CacheBackend::gcra_acquire`]).
    ///
    /// # Errors
    ///
    /// A [`GcraError`] when there is no decision. Treat every error as "not admitted" where the
    /// budget guards credentials.
    pub async fn acquire(
        &self,
        key: &str,
        limit: impl Into<GcraLimit> + Send,
        fallback: GcraFallback,
    ) -> Result<GcraOutcome, GcraError> {
        self.cache
            .gcra_acquire(&self.ready, key, limit.into(), &*self.clock, fallback)
            .await
    }
}

impl std::fmt::Debug for GcraLimiter {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("GcraLimiter")
            .field("backend", &self.cache.backend_name())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::{GcraLimitConfig, RedisEvictionPolicy};
    use crate::{GcraLimit, GcraLimitError, MAX_GCRA_SPAN};
    use std::num::{NonZeroU32, NonZeroU64};
    use std::time::Duration;

    /// A proof for this crate's unit tests that drive a backend directly, without a limiter.
    #[cfg(feature = "memory")]
    pub(crate) const fn gcra_ready(eviction: RedisEvictionPolicy) -> super::GcraReady {
        super::GcraReady { eviction }
    }

    fn config(seconds: u64, burst: u32) -> Result<GcraLimitConfig, GcraLimitError> {
        GcraLimitConfig::new(
            NonZeroU64::new(seconds).unwrap(),
            NonZeroU32::new(burst).unwrap(),
        )
    }

    /// The span limit holds exactly at 100 years and one second past it, on construction and
    /// on deserialization alike.
    #[test]
    fn a_configured_limit_is_valid_up_to_the_span_and_no_further() {
        let span = MAX_GCRA_SPAN.as_secs();
        let widest = config(span, 1).unwrap();
        assert_eq!(GcraLimit::from(widest).period(), MAX_GCRA_SPAN);
        assert_eq!(config(span + 1, 1), Err(GcraLimitError::SpanTooLong));
        assert_eq!(config(span / 2, 2).unwrap().burst_size().get(), 2);
        assert_eq!(config(span / 2 + 1, 2), Err(GcraLimitError::SpanTooLong));
        assert_eq!(config(u64::MAX, 1), Err(GcraLimitError::SpanTooLong));
        // The largest burst at one second per request is the span in seconds (fits a u32).
        let most = u32::try_from(span).unwrap();
        let one = config(1, most).unwrap();
        assert_eq!(
            GcraLimit::from(one),
            GcraLimit::new(Duration::from_secs(1), NonZeroU32::new(most).unwrap()).unwrap()
        );
        assert_eq!(config(1, most + 1), Err(GcraLimitError::SpanTooLong));
        assert_eq!(config(1, u32::MAX), Err(GcraLimitError::SpanTooLong));
        assert_eq!(one.seconds_per_request().get(), 1);
        assert_eq!(one.limit(), GcraLimit::from(one));

        let parse = |seconds: u64, burst: u32| {
            serde_json::from_str::<GcraLimitConfig>(&format!(
                r#"{{"seconds_per_request":{seconds},"burst_size":{burst}}}"#
            ))
        };
        assert_eq!(parse(span, 1).unwrap(), widest);
        let error = parse(span + 1, 1).unwrap_err().to_string();
        assert!(error.contains("100 years"), "{error}");
        for invalid in [
            r#"{"seconds_per_request":0,"burst_size":1}"#,
            r#"{"seconds_per_request":1,"burst_size":0}"#,
            r#"{"seconds_per_request":1}"#,
            r#"{"seconds_per_request":1,"burst_size":1,"burst":2}"#,
        ] {
            assert!(
                serde_json::from_str::<GcraLimitConfig>(invalid).is_err(),
                "{invalid}"
            );
        }
        assert_eq!(
            serde_json::to_string(&config(60, 5).unwrap()).unwrap(),
            r#"{"seconds_per_request":60,"burst_size":5}"#
        );
    }

    /// The default is fail-fast, and the configuration spells the variants in snake case.
    #[test]
    fn redis_eviction_defaults_to_require_no_eviction() {
        assert_eq!(
            RedisEvictionPolicy::default(),
            RedisEvictionPolicy::RequireNoEviction
        );
        for (text, policy) in [
            (
                "\"require_no_eviction\"",
                RedisEvictionPolicy::RequireNoEviction,
            ),
            (
                "\"accept_eviction_risk\"",
                RedisEvictionPolicy::AcceptEvictionRisk,
            ),
        ] {
            assert_eq!(
                serde_json::from_str::<RedisEvictionPolicy>(text).unwrap(),
                policy
            );
            assert_eq!(serde_json::to_string(&policy).unwrap(), text);
        }
        assert!(serde_json::from_str::<RedisEvictionPolicy>("\"RequireNoEviction\"").is_err());
    }
}
