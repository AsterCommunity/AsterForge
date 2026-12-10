//! Redis cache backend with local fallback support.
//!
//! Operations are bounded by short timeouts so a slow Redis instance does not stall request paths.
//! When Redis becomes unavailable, writes are mirrored into an in-memory fallback and availability
//! checks are rate-limited until the cooldown expires. Only connectivity failures and transient
//! server states open the fallback circuit; deterministic command errors (for example WRONGTYPE)
//! are logged and fall back for that single operation without degrading the backend.
//! Cache groups have their own rules (see `groups`).

use crate::{
    CacheBackend, CacheBackendFailurePolicy, CacheEndpoint, CacheError, CacheEvent, CacheGroup,
    CacheMetrics, GcraError, GcraEvent, GcraFallback, GcraLimit, GcraOutcome, GcraReady,
    GcraSource, GcraStartupError, GroupFill, GroupLookup, MAX_COUNTER_VALUE, RedisCircuitReason,
    RedisEvictionPolicy, Result, backend::memory::MemoryCache,
};
use aster_forge_redis::RedisDriverError;
use aster_forge_utils::numbers::duration_to_u64_millis_saturating;
use aster_forge_utils::time::TimeSource;
use async_trait::async_trait;
use std::future::Future;
use std::time::{Duration, Instant};

mod circuit;
mod client;
mod gcra_checks;
mod groups;
mod operation;
mod pending;
mod scripts;
mod startup;

use circuit::{CircuitEpoch, RedisAvailability, RedisFailure};
use client::{RedisClient, RedisConnectionManager};
use gcra_checks::{DeferredGcraChecks, GcraReadiness};
use operation::{CommandErrorEdges, RedisOperation};
use pending::PendingDeletes;
use scripts::gcra_decision_from_reply;
use startup::{apply_redis_eviction, check_redis_version, startup_check_error};

const REDIS_CACHE_OPERATION_TIMEOUT: Duration = Duration::from_millis(250);
const REDIS_CACHE_CONNECTION_POLICY: aster_forge_redis::RedisConnectionPolicy =
    aster_forge_redis::RedisConnectionPolicy {
        response_timeout: REDIS_CACHE_OPERATION_TIMEOUT,
        connection_timeout: Duration::from_millis(500),
        reconnect_min_delay: Duration::from_millis(100),
        reconnect_max_delay: Duration::from_millis(500),
        reconnect_retries: 1,
    };
const REDIS_CACHE_FALLBACK_COOLDOWN: Duration = Duration::from_secs(5);

/// Prefix of every GCRA bucket key. It starts with `0xFF`, which no UTF-8 string does, so no
/// byte-API key (always a `&str`) can name, overwrite or delete a bucket.
pub(crate) const GCRA_KEY_PREFIX: &[u8] = b"\xff\xfeaster-forge-gcra\0";

/// The Redis key of a GCRA bucket.
fn gcra_redis_key(key: &str) -> Vec<u8> {
    let mut redis_key = Vec::with_capacity(GCRA_KEY_PREFIX.len() + key.len());
    redis_key.extend_from_slice(GCRA_KEY_PREFIX);
    redis_key.extend_from_slice(key.as_bytes());
    redis_key
}

/// A read Redis answered: hit or miss, at TRACE only, never the key. A read the local fallback
/// answered is traced by it, with `source = "local_fallback"`.
fn trace_lookup(operation: RedisOperation, hit: bool) {
    aster_forge_logging::trace!(
        operation = operation.as_str(),
        hit,
        source = "redis",
        "cache lookup"
    );
}

/// Redis cache backend with a short-lived local memory fallback.
pub struct RedisCache {
    inner: RedisCacheInner<RedisConnectionManager>,
}

struct RedisCacheInner<R> {
    redis: R,
    default_ttl: u64,
    /// Byte shadows and, in their own stores, the fallback buckets and fallback groups.
    local: MemoryCache,
    availability: RedisAvailability,
    command_errors: CommandErrorEdges,
    /// Group deletes Redis did not confirm.
    pending: PendingDeletes,
    /// Whether kept group deletes collapsed into their roots (WARN once per run).
    pending_collapse: aster_forge_logging::FailureEdge,
    metrics: CacheMetrics,
    /// What an unreachable Redis at startup does: refuse, or start on the local fallback (and
    /// defer GCRA's checks, see `gcra_checks`).
    failure_policy: CacheBackendFailurePolicy,
    /// GCRA's checks, when Redis was unreachable while they ran.
    gcra_checks: DeferredGcraChecks,
}

impl RedisCache {
    /// Creates a Redis cache from a Redis URL and default TTL in seconds, reporting to `metrics`
    /// ([`CacheMetrics::disabled`] to report nothing). Redis must answer a first `PING`; the
    /// product's cache goes through [`create_cache`](crate::create_cache), whose
    /// [`CacheBackendFailurePolicy`] decides what an unreachable Redis does. GCRA's startup checks
    /// are not part of construction; see [`GcraLimiter::new`](crate::GcraLimiter::new).
    ///
    /// # Errors
    ///
    /// Returns [`CacheError`] when the URL is invalid or the first `PING` fails.
    pub async fn new(url: &str, default_ttl: u64, metrics: CacheMetrics) -> Result<Self> {
        Self::open(
            &aster_forge_redis::RedisEndpoint::Url(url.to_owned()),
            default_ttl,
            metrics,
            CacheBackendFailurePolicy::ReturnError,
        )
        .await
    }

    /// Sets how many live GCRA buckets the local fallback keeps (default
    /// [`DEFAULT_GCRA_BUCKET_CAPACITY`](crate::DEFAULT_GCRA_BUCKET_CAPACITY)).
    ///
    /// Configure this at construction, before the cache is used: it replaces the fallback's
    /// bucket map, so fallback buckets recorded so far are dropped.
    #[must_use]
    pub fn with_gcra_capacity(mut self, capacity: std::num::NonZeroUsize) -> Self {
        self.inner.local = self.inner.local.with_gcra_capacity(capacity);
        self
    }

    /// Creates a Redis cache from a base URL and raw credentials. Redis must answer a first
    /// `PING`, as for [`Self::new`].
    ///
    /// # Errors
    ///
    /// Returns [`CacheError`] when credential injection or URL parsing fails, or the first
    /// `PING` fails.
    pub async fn from_credentials(
        base_url: &str,
        username: Option<&str>,
        password: Option<&str>,
        default_ttl: u64,
        metrics: CacheMetrics,
    ) -> Result<Self> {
        let endpoint = aster_forge_redis::RedisEndpoint::Credentials {
            base_url: base_url.to_owned(),
            username: username.map(str::to_owned),
            password: password.map(str::to_owned),
        };
        Self::open(
            &endpoint,
            default_ttl,
            metrics,
            CacheBackendFailurePolicy::ReturnError,
        )
        .await
    }

    /// The Redis cache [`create_cache`](crate::create_cache) builds: `failure_policy` decides
    /// what a Redis that does not answer the first `PING` does.
    pub(crate) async fn from_endpoint(
        endpoint: &CacheEndpoint,
        default_ttl: u64,
        metrics: CacheMetrics,
        failure_policy: CacheBackendFailurePolicy,
    ) -> Result<Self> {
        let endpoint = match endpoint {
            CacheEndpoint::Url(url) => aster_forge_redis::RedisEndpoint::Url(url.clone()),
            CacheEndpoint::Credentials {
                base_url,
                username,
                password,
            } => aster_forge_redis::RedisEndpoint::Credentials {
                base_url: base_url.clone(),
                username: username.clone(),
                password: password.clone(),
            },
        };
        Self::open(&endpoint, default_ttl, metrics, failure_policy).await
    }

    /// Builds the client and its connection manager, which connects on the first command and
    /// reconnects by itself, then sends the first `PING` (see
    /// [`RedisCacheInner::first_contact`]).
    async fn open(
        endpoint: &aster_forge_redis::RedisEndpoint,
        default_ttl: u64,
        metrics: CacheMetrics,
        failure_policy: CacheBackendFailurePolicy,
    ) -> Result<Self> {
        let client = aster_forge_redis::client(endpoint)?;
        let conn = aster_forge_redis::connection_manager(client, REDIS_CACHE_CONNECTION_POLICY)?;
        let mut inner =
            RedisCacheInner::new(RedisConnectionManager::new(conn), default_ttl, metrics);
        inner.failure_policy = failure_policy;
        inner.first_contact().await?;
        Ok(Self { inner })
    }
}

impl<R> RedisCacheInner<R>
where
    R: RedisClient,
{
    fn new(redis: R, default_ttl: u64, metrics: CacheMetrics) -> Self {
        Self {
            redis,
            default_ttl,
            local: MemoryCache::local_fallback(default_ttl, metrics.clone()),
            availability: RedisAvailability::default(),
            command_errors: CommandErrorEdges::default(),
            pending: PendingDeletes::default(),
            pending_collapse: aster_forge_logging::FailureEdge::new(),
            metrics,
            failure_policy: CacheBackendFailurePolicy::ReturnError,
            gcra_checks: DeferredGcraChecks::default(),
        }
    }

    /// The first `PING`, which opens the connection. An answer starts the cache on Redis. A
    /// configuration error (failed authentication, a refused TLS handshake) is returned whatever
    /// the policy (#388). An unavailable Redis is returned under
    /// [`CacheBackendFailurePolicy::ReturnError`]; under
    /// [`CacheBackendFailurePolicy::FallbackToMemory`] the cache starts with its fallback circuit
    /// open, serves from the local fallback, and reconnects when the circuit lets a probe through
    /// (#614): the same state a runtime outage leaves it in.
    async fn first_contact(&self) -> Result<()> {
        let Err(error) = self.redis.ping().await else {
            return Ok(());
        };
        let error = CacheError::RedisClient(aster_forge_redis::RedisClientError::Connect(
            RedisDriverError::from(error),
        ));
        match self.failure_policy {
            CacheBackendFailurePolicy::FallbackToMemory if error.is_unavailable() => {
                self.availability
                    .mark_failure(Instant::now(), REDIS_CACHE_FALLBACK_COOLDOWN);
                aster_forge_logging::warn!(
                    error = &error as &dyn std::error::Error,
                    cooldown_ms = duration_to_u64_millis_saturating(REDIS_CACHE_FALLBACK_COOLDOWN),
                    "redis cache unreachable at startup; serving from the local fallback until \
                     redis answers"
                );
                self.metrics.record(CacheEvent::StartedOnLocalFallback);
                Ok(())
            }
            CacheBackendFailurePolicy::FallbackToMemory
            | CacheBackendFailurePolicy::ReturnError => Err(error),
        }
    }

    async fn get_local_bytes(&self, key: &str) -> Option<Vec<u8>> {
        self.local.get_bytes(key).await
    }

    async fn set_local_bytes(&self, key: &str, value: Vec<u8>, ttl_secs: Option<u64>) {
        self.local.set_bytes(key, value, ttl_secs).await;
    }

    async fn set_local_bytes_if_absent(
        &self,
        key: &str,
        value: Vec<u8>,
        ttl_secs: Option<u64>,
    ) -> bool {
        self.local.set_bytes_if_absent(key, value, ttl_secs).await
    }

    async fn delete_local(&self, key: &str) {
        self.local.delete(key).await;
    }

    /// Runs one Redis operation under the timeout and the fallback circuit, and says why there
    /// was no answer. Most callers treat both failures alike (`.ok()`); `gcra_acquire` lets only
    /// [`RedisFailure::Unavailable`] reach the caller's fallback policy.
    async fn redis_operation<T, Fut>(
        &self,
        operation: RedisOperation,
        future: Fut,
    ) -> std::result::Result<T, RedisFailure>
    where
        T: Send,
        Fut: Future<Output = redis::RedisResult<T>> + Send,
    {
        let epoch = match self.availability.admit(Instant::now()) {
            Ok(epoch) => epoch,
            Err(remaining) => {
                aster_forge_logging::trace!(
                    operation = operation.as_str(),
                    remaining_ms = duration_to_u64_millis_saturating(remaining),
                    "redis cache circuit open; skipping redis operation"
                );
                return Err(RedisFailure::Unavailable);
            }
        };

        match tokio::time::timeout(REDIS_CACHE_OPERATION_TIMEOUT, future).await {
            Ok(Ok(value)) => {
                self.mark_redis_success(operation, epoch);
                Ok(value)
            }
            Ok(Err(error)) => {
                let error = RedisDriverError::from(error);
                self.mark_redis_error(operation, &error);
                Err(if error.is_unavailable() {
                    RedisFailure::Unavailable
                } else {
                    RedisFailure::Command
                })
            }
            Err(_) => {
                self.mark_redis_timeout(operation);
                Err(RedisFailure::Unavailable)
            }
        }
    }

    /// One `INFO` section for GCRA's startup checks, under the operation timeout and outside the
    /// fallback circuit (these checks decide whether to start, not how to degrade).
    async fn startup_info(
        &self,
        section: &'static str,
        command: &'static str,
    ) -> std::result::Result<String, GcraStartupError> {
        match tokio::time::timeout(REDIS_CACHE_OPERATION_TIMEOUT, self.redis.info(section)).await {
            Ok(Ok(info)) => Ok(info),
            Ok(Err(error)) => Err(startup_check_error(command, error.into())),
            Err(_) => Err(GcraStartupError::RedisTimedOut {
                command,
                timeout_ms: duration_to_u64_millis_saturating(REDIS_CACHE_OPERATION_TIMEOUT),
            }),
        }
    }

    #[cfg(test)]
    fn redis_unavailable_for(&self) -> Option<Duration> {
        self.availability.unavailable_for(Instant::now())
    }

    /// Records a success of an operation admitted in circuit `epoch`; only a success from the
    /// current epoch can close the circuit (see [`RedisAvailability::mark_success`]).
    fn mark_redis_success(&self, operation: RedisOperation, epoch: CircuitEpoch) {
        if self.availability.mark_success(epoch) {
            // Redis is authoritative again: no group entry filled in the fallback during the
            // outage may be served by the next one.
            self.local.clear_groups();
            aster_forge_logging::info!(
                operation = operation.as_str(),
                "redis cache recovered; closing fallback circuit"
            );
            self.metrics.record(CacheEvent::RedisCircuitClosed);
        }
        if self.command_errors.of(operation).recovered() {
            aster_forge_logging::info!(
                operation = operation.as_str(),
                "redis cache command succeeds again"
            );
        }
    }

    fn mark_redis_error(&self, operation: RedisOperation, error: &RedisDriverError) {
        if !error.is_unavailable() {
            // A command error repeats per request: once per run of the operation at WARN (P3).
            if self.command_errors.of(operation).failed() {
                aster_forge_logging::warn!(
                    operation = operation.as_str(),
                    error = error as &dyn std::error::Error,
                    "redis cache command error; leaving fallback circuit closed"
                );
            } else {
                aster_forge_logging::debug!(
                    operation = operation.as_str(),
                    error = error as &dyn std::error::Error,
                    "redis cache command error again"
                );
            }
            self.metrics.record(CacheEvent::RedisCommandFailed {
                operation: operation.as_str(),
            });
            return;
        }
        if self
            .availability
            .mark_failure(Instant::now(), REDIS_CACHE_FALLBACK_COOLDOWN)
        {
            self.metrics.record(CacheEvent::RedisCircuitOpened {
                reason: RedisCircuitReason::Unavailable,
            });
            aster_forge_logging::warn!(
                operation = operation.as_str(),
                error = error as &dyn std::error::Error,
                cooldown_ms = duration_to_u64_millis_saturating(REDIS_CACHE_FALLBACK_COOLDOWN),
                "redis cache unavailable; using local fallback temporarily"
            );
        } else {
            aster_forge_logging::debug!(
                operation = operation.as_str(),
                error = error as &dyn std::error::Error,
                "redis cache operation failed while fallback circuit is already open"
            );
        }
    }

    fn mark_redis_timeout(&self, operation: RedisOperation) {
        if self
            .availability
            .mark_failure(Instant::now(), REDIS_CACHE_FALLBACK_COOLDOWN)
        {
            self.metrics.record(CacheEvent::RedisCircuitOpened {
                reason: RedisCircuitReason::Timeout,
            });
            aster_forge_logging::warn!(
                operation = operation.as_str(),
                timeout_ms = duration_to_u64_millis_saturating(REDIS_CACHE_OPERATION_TIMEOUT),
                cooldown_ms = duration_to_u64_millis_saturating(REDIS_CACHE_FALLBACK_COOLDOWN),
                "redis cache operation timed out; using local fallback temporarily"
            );
        } else {
            aster_forge_logging::debug!(
                operation = operation.as_str(),
                timeout_ms = duration_to_u64_millis_saturating(REDIS_CACHE_OPERATION_TIMEOUT),
                "redis cache operation timed out while fallback circuit is already open"
            );
        }
    }
}

impl<R> RedisCacheInner<R>
where
    R: RedisClient,
{
    async fn health_check(&self) -> Result<()> {
        let epoch = self
            .availability
            .admit(Instant::now())
            .map_err(|remaining| CacheError::RedisFallbackMode {
                remaining_ms: remaining.as_millis(),
            })?;

        match tokio::time::timeout(REDIS_CACHE_OPERATION_TIMEOUT, self.redis.ping()).await {
            Ok(Ok(_)) => {
                self.mark_redis_success(RedisOperation::HealthCheck, epoch);
                // Deferred GCRA checks are rechecked here too, so health reports them without
                // GCRA traffic.
                if self.gcra_readiness().await == GcraReadiness::Fallback
                    && let Some(error) = self.gcra_checks.failure().await
                {
                    return Err(CacheError::GcraChecksFailed(error));
                }
                Ok(())
            }
            Ok(Err(error)) => {
                let error = RedisDriverError::from(error);
                self.mark_redis_error(RedisOperation::HealthCheck, &error);
                Err(CacheError::RedisHealthCheck(error))
            }
            Err(_) => {
                self.mark_redis_timeout(RedisOperation::HealthCheck);
                Err(CacheError::RedisHealthCheckTimeout {
                    timeout_ms: REDIS_CACHE_OPERATION_TIMEOUT.as_millis(),
                })
            }
        }
    }

    async fn get_bytes(&self, key: &str) -> Option<Vec<u8>> {
        match self
            .redis_operation(RedisOperation::Get, self.redis.get(key))
            .await
            .ok()
        {
            // A successful Redis read makes Redis authoritative for this key: a local
            // shadow left by a previous outage is redundant at best and stale at worst,
            // and keeping it would resurrect never-persisted data during the next outage.
            Some(value) => {
                trace_lookup(RedisOperation::Get, value.is_some());
                self.delete_local(key).await;
                value
            }
            None => self.get_local_bytes(key).await,
        }
    }

    async fn take_bytes(&self, key: &str) -> Option<Vec<u8>> {
        match self
            .redis_operation(RedisOperation::Take, self.redis.take(key))
            .await
            .ok()
        {
            Some(value) => {
                trace_lookup(RedisOperation::Take, value.is_some());
                self.delete_local(key).await;
                value
            }
            None => self.local.take_bytes(key).await,
        }
    }

    async fn set_bytes(&self, key: &str, value: Vec<u8>, ttl_secs: Option<u64>) {
        let ttl = ttl_secs.unwrap_or(self.default_ttl);
        if ttl == 0 {
            // Redis rejects SETEX with a zero TTL. An immediate delete produces the
            // documented "expires immediately" observable state without issuing an
            // invalid command.
            self.delete(key).await;
            return;
        }
        if self
            .redis_operation(
                RedisOperation::Set,
                self.redis.set_ex(key, value.clone(), ttl),
            )
            .await
            .ok()
            .is_some()
        {
            self.delete_local(key).await;
        } else {
            self.set_local_bytes(key, value, ttl_secs).await;
        }
    }

    async fn set_bytes_if_absent(&self, key: &str, value: Vec<u8>, ttl_secs: Option<u64>) -> bool {
        let ttl = ttl_secs.unwrap_or(self.default_ttl);
        if ttl == 0 {
            // A zero-TTL insert expires immediately, so the outcome only depends on
            // whether a live value exists; nothing is retained either way.
            return match self
                .redis_operation(RedisOperation::SetIfAbsent, self.redis.get(key))
                .await
                .ok()
            {
                Some(existing) => {
                    self.delete_local(key).await;
                    existing.is_none()
                }
                None => self.set_local_bytes_if_absent(key, value, Some(0)).await,
            };
        }
        match self
            .redis_operation(
                RedisOperation::SetIfAbsent,
                self.redis.set_nx_ex(key, value.clone(), ttl),
            )
            .await
            .ok()
        {
            Some(Some(_)) => {
                self.delete_local(key).await;
                true
            }
            Some(None) => {
                self.delete_local(key).await;
                false
            }
            None => self.set_local_bytes_if_absent(key, value, ttl_secs).await,
        }
    }

    async fn increment(&self, key: &str, delta: u64, ttl_secs: Option<u64>) -> Option<u64> {
        if delta > MAX_COUNTER_VALUE {
            return None;
        }
        let ttl = ttl_secs.unwrap_or(self.default_ttl);
        match self
            .redis_operation(
                RedisOperation::Increment,
                self.redis.increment(key, delta, ttl),
            )
            .await
            .ok()
        {
            // Redis answered, so it is authoritative for the counter: drop any local shadow
            // left from an outage. A nil reply is a rejected value, not an outage.
            Some(value) => {
                self.delete_local(key).await;
                value.as_deref().and_then(crate::parse_counter)
            }
            // Unreachable Redis or a command error: count in the local fallback, like every
            // other write. Counts made during an outage stay local to this instance.
            None => self.local.increment(key, delta, ttl_secs).await,
        }
    }

    async fn check_gcra_support(
        &self,
        eviction: RedisEvictionPolicy,
    ) -> std::result::Result<(), GcraStartupError> {
        match self.run_gcra_checks(eviction).await {
            // The product chose to start without Redis: GCRA starts on the caller's fallbacks and
            // checks Redis when it answers (see `gcra_checks`).
            Err(error)
                if self.failure_policy == CacheBackendFailurePolicy::FallbackToMemory
                    && gcra_checks::is_unavailable(&error) =>
            {
                self.gcra_checks.defer(eviction).await;
                aster_forge_logging::warn!(
                    error = &error as &dyn std::error::Error,
                    "GCRA startup checks deferred: redis is unavailable; acquisitions use their \
                     fallback until redis answers and passes the checks"
                );
                self.metrics.record_gcra(GcraEvent::ChecksDeferred);
                Ok(())
            }
            result => result,
        }
    }

    /// GCRA's checks: Redis 5.0 or later, and `eviction` applied to its eviction setting.
    async fn run_gcra_checks(
        &self,
        eviction: RedisEvictionPolicy,
    ) -> std::result::Result<(), GcraStartupError> {
        // Fail fast: an old server would otherwise surface only at runtime, as a script error.
        let server = self.startup_info("server", "INFO server").await?;
        check_redis_version(&server)?;
        // `INFO`, not `CONFIG GET`: managed Redis services often disable `CONFIG`.
        let memory = self.startup_info("memory", "INFO memory").await;
        apply_redis_eviction(memory, eviction)
    }

    /// Whether GCRA may use Redis: always, unless its checks were deferred. Then, when the
    /// circuit lets a probe through (and a failed check's cooldown has passed), one call reruns
    /// them; the others, and every call until they pass, use the fallback.
    async fn gcra_readiness(&self) -> GcraReadiness {
        if !self.gcra_checks.owed() {
            return GcraReadiness::Redis;
        }
        let Some(mut state) = self.gcra_checks.try_lock() else {
            return GcraReadiness::Fallback;
        };
        let Some(deferred) = state.as_mut() else {
            return GcraReadiness::Redis;
        };
        let now = Instant::now();
        if deferred
            .failed
            .as_ref()
            .is_some_and(|(_, retry_at)| now < *retry_at)
        {
            return GcraReadiness::Fallback;
        }
        let Ok(epoch) = self.availability.admit(now) else {
            return GcraReadiness::Fallback;
        };
        match self.run_gcra_checks(deferred.eviction).await {
            Ok(()) => {
                self.mark_redis_success(RedisOperation::GcraCheck, epoch);
                self.gcra_checks.settle(&mut state);
                aster_forge_logging::info!(
                    "GCRA checks passed now that redis answers; acquisitions use redis"
                );
                GcraReadiness::Redis
            }
            Err(GcraStartupError::RedisUnavailable { error, .. }) => {
                self.mark_redis_error(RedisOperation::GcraCheck, &error);
                GcraReadiness::Fallback
            }
            Err(GcraStartupError::RedisTimedOut { .. }) => {
                self.mark_redis_timeout(RedisOperation::GcraCheck);
                GcraReadiness::Fallback
            }
            Err(error) => {
                // Redis answered: the circuit closes, only GCRA stays on the fallback.
                self.mark_redis_success(RedisOperation::GcraCheck, epoch);
                if self.gcra_checks.failing.failed() {
                    aster_forge_logging::error!(
                        error = &error as &dyn std::error::Error,
                        "redis failed the deferred GCRA checks; GCRA acquisitions stay on their \
                         fallback until it passes them"
                    );
                } else {
                    aster_forge_logging::debug!(
                        error = &error as &dyn std::error::Error,
                        "redis failed the deferred GCRA checks again"
                    );
                }
                self.metrics.record_gcra(GcraEvent::LateChecksFailed);
                deferred.failed = Some((
                    error,
                    now.checked_add(REDIS_CACHE_FALLBACK_COOLDOWN)
                        .unwrap_or(now),
                ));
                GcraReadiness::Fallback
            }
        }
    }

    async fn gcra_acquire(
        &self,
        _ready: &GcraReady,
        key: &str,
        limit: GcraLimit,
        clock: &dyn TimeSource,
        fallback: GcraFallback,
    ) -> std::result::Result<GcraOutcome, GcraError> {
        crate::rate::gcra::check_key(key)?;
        if self.gcra_readiness().await == GcraReadiness::Fallback {
            return self.gcra_fallback(key, limit, clock, fallback);
        }
        let redis_key = gcra_redis_key(key);
        match self
            .redis_operation(
                RedisOperation::GcraAcquire,
                self.redis
                    .gcra(&redis_key, limit.period_micros(), limit.burst().get()),
            )
            .await
        {
            // Redis decided with its own clock. The fallback's buckets are untouched: they live
            // in a separate map, so neither this answer nor any byte call can reset them.
            Ok(reply) => gcra_decision_from_reply(reply)
                .map(|decision| GcraOutcome::new(decision, GcraSource::Backend)),
            // A deterministic error (permissions, a script error) is not an outage: falling back
            // would quietly make every acquisition per-instance while Redis looks healthy.
            Err(RedisFailure::Command) => Err(GcraError::CommandFailed),
            Err(RedisFailure::Unavailable) => self.gcra_fallback(key, limit, clock, fallback),
        }
    }

    /// An acquisition Redis cannot decide (unavailable, or its deferred checks have not passed):
    /// the caller's [`GcraFallback`] applies.
    fn gcra_fallback(
        &self,
        key: &str,
        limit: GcraLimit,
        clock: &dyn TimeSource,
        fallback: GcraFallback,
    ) -> std::result::Result<GcraOutcome, GcraError> {
        self.metrics.record_gcra(GcraEvent::RedisUnavailable);
        match fallback {
            GcraFallback::Local => {
                aster_forge_logging::debug!(
                    operation = "gcra_acquire",
                    fallback = "local",
                    "redis cache unavailable for a GCRA acquisition; using this instance's local \
                     bucket"
                );
                let decision = self.local.gcra_decide(key, limit, clock)?;
                // Counted only when the local bucket decided (a refusal is a decision).
                self.metrics.record_gcra(GcraEvent::FallbackUsed);
                Ok(GcraOutcome::new(decision, GcraSource::LocalFallback))
            }
            GcraFallback::Refuse => {
                aster_forge_logging::debug!(
                    operation = "gcra_acquire",
                    fallback = "refuse",
                    "redis cache unavailable for a GCRA acquisition; refusing"
                );
                Err(GcraError::Unavailable)
            }
        }
    }

    async fn delete(&self, key: &str) {
        self.delete_local(key).await;
        let _: Option<()> = self
            .redis_operation(RedisOperation::Delete, self.redis.delete(key))
            .await
            .ok();
    }

    async fn delete_many(&self, keys: &[String]) {
        for key in keys {
            self.delete_local(key).await;
        }
        if !keys.is_empty() {
            let keys: Vec<&[u8]> = keys.iter().map(String::as_bytes).collect();
            let _: Option<()> = self
                .redis_operation(RedisOperation::DeleteMany, self.redis.delete_keys(&keys))
                .await
                .ok();
        }
    }
}

#[async_trait]
impl CacheBackend for RedisCache {
    fn backend_name(&self) -> &'static str {
        "redis"
    }

    fn scope(&self) -> crate::CacheScope {
        crate::CacheScope::Shared
    }

    async fn health_check(&self) -> Result<()> {
        self.inner.health_check().await
    }

    async fn get_bytes(&self, key: &str) -> Option<Vec<u8>> {
        self.inner.get_bytes(key).await
    }

    async fn take_bytes(&self, key: &str) -> Option<Vec<u8>> {
        self.inner.take_bytes(key).await
    }

    async fn set_bytes(&self, key: &str, value: Vec<u8>, ttl_secs: Option<u64>) {
        self.inner.set_bytes(key, value, ttl_secs).await;
    }

    async fn set_bytes_if_absent(&self, key: &str, value: Vec<u8>, ttl_secs: Option<u64>) -> bool {
        self.inner.set_bytes_if_absent(key, value, ttl_secs).await
    }

    async fn increment(&self, key: &str, delta: u64, ttl_secs: Option<u64>) -> Option<u64> {
        self.inner.increment(key, delta, ttl_secs).await
    }

    async fn check_gcra_support(
        &self,
        eviction: RedisEvictionPolicy,
    ) -> std::result::Result<(), GcraStartupError> {
        self.inner.check_gcra_support(eviction).await
    }

    async fn gcra_acquire(
        &self,
        ready: &GcraReady,
        key: &str,
        limit: GcraLimit,
        clock: &dyn TimeSource,
        fallback: GcraFallback,
    ) -> std::result::Result<GcraOutcome, GcraError> {
        self.inner
            .gcra_acquire(ready, key, limit, clock, fallback)
            .await
    }

    async fn delete(&self, key: &str) {
        self.inner.delete(key).await;
    }

    async fn delete_many(&self, keys: &[String]) {
        self.inner.delete_many(keys).await;
    }

    async fn lookup_in_group(&self, group: &CacheGroup, leaf: &str) -> GroupLookup {
        self.inner.lookup_in_group(group, leaf).await
    }

    async fn fill_in_group(&self, fill: GroupFill, value: Vec<u8>, ttl_secs: Option<u64>) -> bool {
        self.inner.fill_in_group(fill, value, ttl_secs).await
    }

    async fn delete_in_group(&self, group: &CacheGroup, leaves: &[&str]) {
        self.inner.delete_in_group(group, leaves).await;
    }

    async fn invalidate_group(&self, group: &CacheGroup) {
        self.inner.invalidate_group(group).await;
    }
}

#[cfg(test)]
mod tests;
