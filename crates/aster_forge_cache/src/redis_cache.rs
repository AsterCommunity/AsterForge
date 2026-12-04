//! Redis cache backend with local fallback support.
//!
//! Operations are bounded by short timeouts so a slow Redis instance does not stall request paths.
//! When Redis becomes unavailable, writes are mirrored into an in-memory fallback and availability
//! checks are rate-limited until the cooldown expires. Only connectivity failures and transient
//! server states open the fallback circuit; deterministic command errors (for example WRONGTYPE)
//! are logged and fall back for that single operation without degrading the backend.

use super::{
    CacheBackend, CacheEndpoint, CacheError, CacheEvent, CacheMetrics, GcraDecision, GcraError,
    GcraEvent, GcraFallback, GcraLimit, GcraOutcome, GcraReady, GcraSource, GcraStartupError,
    MAX_COUNTER_VALUE, RedisCircuitReason, RedisEvictionPolicy, Result, memory::MemoryCache,
};
use aster_forge_utils::time::Clock;
use async_trait::async_trait;
use redis::{AsyncCommands, ExistenceCheck, SetExpiry, SetOptions};
use std::future::Future;
use std::sync::Mutex;
use std::time::{Duration, Instant};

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

/// `increment` as one atomic script: Redis runs a script without interleaving other commands.
///
/// A value that is not a non-negative integer, a key of another type, or an overflowing result
/// returns `false` (nil) and leaves the key unchanged; `INCRBY` does the 64-bit arithmetic and
/// rejects leading zeros. The new value is returned as the stored string: Lua numbers are
/// doubles, so returning `INCRBY`'s integer through Lua would round values above 2^53. The TTL
/// (`ARGV[2]`) applies only when the key was created: `0` deletes it again (nothing is retained),
/// and a TTL Redis rejects behaves like `0` rather than leaving a counter that never expires.
const INCREMENT_SCRIPT: &str = r"
local current = redis.pcall('GET', KEYS[1])
if type(current) == 'table' then
    return false
end
if current and not string.match(current, '^%d+$') then
    return false
end
local incremented = redis.pcall('INCRBY', KEYS[1], ARGV[1])
if type(incremented) == 'table' then
    return false
end
local next_value = redis.call('GET', KEYS[1])
if not current then
    if tonumber(ARGV[2]) == 0 then
        redis.call('DEL', KEYS[1])
    else
        local expired = redis.pcall('EXPIRE', KEYS[1], ARGV[2])
        if type(expired) == 'table' then
            redis.call('DEL', KEYS[1])
        end
    end
end
return next_value
";

/// The oldest Redis `gcra_acquire` supports: its script reads `TIME` and then writes, which needs
/// effects replication (the default since Redis 5.0; Redis 7 only replicates effects).
pub(crate) const MIN_REDIS_VERSION: (u32, u32) = (5, 0);
const MIN_REDIS_VERSION_TEXT: &str = "5.0";

/// Prefix of every GCRA bucket key. It starts with `0xFF`, which no UTF-8 string does, so no
/// byte-API key (always a `&str`) can name, overwrite, delete or scan a bucket.
pub(crate) const GCRA_KEY_PREFIX: &[u8] = b"\xff\xfeaster-forge-gcra\0";

/// The Redis key of a GCRA bucket.
fn gcra_redis_key(key: &str) -> Vec<u8> {
    let mut redis_key = Vec::with_capacity(GCRA_KEY_PREFIX.len() + key.len());
    redis_key.extend_from_slice(GCRA_KEY_PREFIX);
    redis_key.extend_from_slice(key.as_bytes());
    redis_key
}

/// The time source of [`GCRA_SCRIPT`]: the Redis server clock, read inside the script, so every
/// instance decides with one clock. `redis.replicate_commands()` comes first: Redis 5 and 6 with
/// `lua-replicate-commands no` reject a write after `TIME` unless the script replicates its
/// effects (the default from Redis 5, and the only mode from Redis 7, where the call is a no-op).
const GCRA_TIME_FROM_SERVER: &str = r"
redis.replicate_commands()
local server_time = redis.call('TIME')
local now = tonumber(server_time[1]) * 1000000 + tonumber(server_time[2])
";

/// `gcra_acquire`'s arithmetic, `gcra::step` line for line, after a time source has set `now`.
///
/// `ARGV` is the period and the burst, validated in Rust so every value stays below 2^53 and
/// Lua's doubles compute exactly. Replies: `{1, remaining}` admitted, `{0, retry_after_micros}`
/// limited (nothing written), `{2, 0}` a clock out of range, `false` (nil) a key of another type
/// or a stored value that is not a canonical TAT below 2^53 (nothing written). The type is read
/// with `TYPE`, so any other error (a permission error, say) aborts the script and surfaces as
/// a command error, not as corrupt state.
///
/// The key's expiry is absolute (`PEXPIREAT`, available on Redis 5.0, unlike `SET … PXAT`), so it
/// does not depend on when the write runs: the key lives through the millisecond
/// `ceil(TAT / 1000) + 1` and is gone after it, never before its TAT and at most two
/// milliseconds after. The extra millisecond keeps the deadline in the future even if the
/// server's clock ticks into the next millisecond between `TIME` and `PEXPIREAT` (a deadline at
/// or before the current millisecond deletes the key at once). The `SET` already carries a
/// relative `PX` to about the same deadline, so a refused `PEXPIREAT` (an ACL, a renamed
/// command) still leaves a key that expires. Numbers are written with `%.0f`, since `tostring`
/// switches to exponent notation.
const GCRA_BODY: &str = r"
if now < 0 or now > 4503599627370496 then
    return {2, 0}
end
local period = tonumber(ARGV[1])
local burst = tonumber(ARGV[2])
local kind = redis.call('TYPE', KEYS[1])['ok']
if kind ~= 'none' and kind ~= 'string' then
    return false
end
local tat = now
if kind == 'string' then
    local stored = redis.call('GET', KEYS[1])
    if #stored > 16 or not (stored == '0' or string.match(stored, '^[1-9]%d*$')) then
        return false
    end
    local parsed = tonumber(stored)
    if parsed > 9007199254740991 then
        return false
    end
    if parsed > tat then
        tat = parsed
    end
end
local ahead = tat - now
local tolerance = (burst - 1) * period
if ahead > tolerance then
    return {0, math.min(ahead - tolerance, period)}
end
local new_tat = tat + period
if new_tat > 9007199254740991 then
    return false
end
local slack = tolerance - ahead
local remaining = math.floor(slack / period)
if (remaining + 1) * period <= slack then
    remaining = remaining + 1
elseif remaining * period > slack then
    remaining = remaining - 1
end
local deadline = math.ceil(new_tat / 1000) + 1
redis.call('SET', KEYS[1], string.format('%.0f', new_tat), 'PX', string.format('%.0f', deadline - math.floor(now / 1000)))
redis.call('PEXPIREAT', KEYS[1], string.format('%.0f', deadline))
return {1, remaining}
";

/// Escapes a literal key prefix for use inside a Redis `SCAN MATCH` glob pattern.
///
/// Redis glob patterns treat `*`, `?`, `[...]` (including ranges and negation) as
/// metacharacters and `\` as the escape character, so a raw prefix containing any of
/// them would match unintended keys — and `invalidate_prefix` would then delete those
/// keys while the intended ones survive. Escaping `\` first, then every metacharacter,
/// makes the prefix match verbatim before the trailing `*` is appended.
fn escape_scan_glob_literal(prefix: &str) -> String {
    prefix
        .replace('\\', "\\\\")
        .replace('*', "\\*")
        .replace('?', "\\?")
        .replace('[', "\\[")
        .replace(']', "\\]")
}

/// Redis cache backend with a short-lived local memory fallback.
pub struct RedisCache {
    inner: RedisCacheInner<RedisConnectionManager>,
}

struct RedisCacheInner<R> {
    redis: R,
    default_ttl: u64,
    /// Byte shadows and, in its own GCRA map, the fallback buckets.
    local: MemoryCache,
    availability: RedisAvailability,
    metrics: CacheMetrics,
}

#[async_trait]
trait RedisClient: Send + Sync {
    async fn get(&self, key: &str) -> redis::RedisResult<Option<Vec<u8>>>;
    async fn take(&self, key: &str) -> redis::RedisResult<Option<Vec<u8>>>;
    async fn set_ex(&self, key: &str, value: Vec<u8>, ttl: u64) -> redis::RedisResult<()>;
    async fn set_nx_ex(
        &self,
        key: &str,
        value: Vec<u8>,
        ttl: u64,
    ) -> redis::RedisResult<Option<String>>;
    async fn delete(&self, key: &str) -> redis::RedisResult<()>;
    async fn increment(
        &self,
        key: &str,
        delta: u64,
        ttl: u64,
    ) -> redis::RedisResult<Option<Vec<u8>>>;
    /// Runs the GCRA script for the bucket at `key` (already prefixed).
    async fn gcra(
        &self,
        key: &[u8],
        period_micros: u64,
        burst: u32,
    ) -> redis::RedisResult<Option<(i64, i64)>>;
    /// One `SCAN` page; keys come back raw, since a scan may meet keys that are not UTF-8.
    async fn scan_prefix(
        &self,
        cursor: u64,
        pattern: &str,
    ) -> redis::RedisResult<(u64, Vec<Vec<u8>>)>;
    async fn delete_keys(&self, keys: &[String]) -> redis::RedisResult<()>;
    async fn ping(&self) -> redis::RedisResult<String>;
    async fn info(&self, section: &'static str) -> redis::RedisResult<String>;
}

struct RedisConnectionManager {
    conn: redis::aio::ConnectionManager,
}

impl RedisConnectionManager {
    fn new(conn: redis::aio::ConnectionManager) -> Self {
        Self { conn }
    }
}

#[async_trait]
impl RedisClient for RedisConnectionManager {
    async fn get(&self, key: &str) -> redis::RedisResult<Option<Vec<u8>>> {
        let mut conn = self.conn.clone();
        conn.get::<_, Option<Vec<u8>>>(key).await
    }

    async fn take(&self, key: &str) -> redis::RedisResult<Option<Vec<u8>>> {
        let mut conn = self.conn.clone();
        redis::Script::new(
            r#"
            local value = redis.call("GET", KEYS[1])
            if value then
                redis.call("DEL", KEYS[1])
            end
            return value
            "#,
        )
        .key(key)
        .invoke_async::<Option<Vec<u8>>>(&mut conn)
        .await
    }

    async fn set_ex(&self, key: &str, value: Vec<u8>, ttl: u64) -> redis::RedisResult<()> {
        let mut conn = self.conn.clone();
        conn.set_ex::<_, _, ()>(key, value, ttl).await
    }

    async fn set_nx_ex(
        &self,
        key: &str,
        value: Vec<u8>,
        ttl: u64,
    ) -> redis::RedisResult<Option<String>> {
        let options = SetOptions::default()
            .conditional_set(ExistenceCheck::NX)
            .with_expiration(SetExpiry::EX(ttl));
        let mut conn = self.conn.clone();
        conn.set_options::<_, _, Option<String>>(key, value, options)
            .await
    }

    async fn delete(&self, key: &str) -> redis::RedisResult<()> {
        let mut conn = self.conn.clone();
        conn.del::<_, ()>(key).await
    }

    async fn increment(
        &self,
        key: &str,
        delta: u64,
        ttl: u64,
    ) -> redis::RedisResult<Option<Vec<u8>>> {
        let mut conn = self.conn.clone();
        redis::Script::new(INCREMENT_SCRIPT)
            .key(key)
            .arg(delta)
            .arg(ttl)
            .invoke_async::<Option<Vec<u8>>>(&mut conn)
            .await
    }

    async fn gcra(
        &self,
        key: &[u8],
        period_micros: u64,
        burst: u32,
    ) -> redis::RedisResult<Option<(i64, i64)>> {
        let mut conn = self.conn.clone();
        redis::Script::new(&gcra_script())
            .key(key)
            .arg(period_micros)
            .arg(burst)
            .invoke_async::<Option<(i64, i64)>>(&mut conn)
            .await
    }

    async fn scan_prefix(
        &self,
        cursor: u64,
        pattern: &str,
    ) -> redis::RedisResult<(u64, Vec<Vec<u8>>)> {
        let mut conn = self.conn.clone();
        let mut scan_cmd = redis::cmd("SCAN");
        scan_cmd
            .arg(cursor)
            .arg("MATCH")
            .arg(pattern)
            .arg("COUNT")
            .arg(100)
            .query_async::<(u64, Vec<Vec<u8>>)>(&mut conn)
            .await
    }

    async fn delete_keys(&self, keys: &[String]) -> redis::RedisResult<()> {
        let mut conn = self.conn.clone();
        conn.del::<_, ()>(keys).await
    }

    async fn ping(&self) -> redis::RedisResult<String> {
        let mut conn = self.conn.clone();
        redis::cmd("PING").query_async::<String>(&mut conn).await
    }

    async fn info(&self, section: &'static str) -> redis::RedisResult<String> {
        let mut conn = self.conn.clone();
        redis::cmd("INFO")
            .arg(section)
            .query_async::<String>(&mut conn)
            .await
    }
}

impl RedisCache {
    /// Creates a Redis cache from a Redis URL and default TTL in seconds, reporting to `metrics`
    /// ([`CacheMetrics::disabled`] to report nothing). GCRA's startup checks are not part of
    /// construction; see [`GcraLimiter::new`](crate::GcraLimiter::new).
    ///
    /// # Errors
    ///
    /// Returns [`CacheError`] when the URL is invalid or the initial Redis connection fails.
    pub async fn new(url: &str, default_ttl: u64, metrics: CacheMetrics) -> Result<Self> {
        Self::connect(
            &aster_forge_redis::RedisEndpoint::Url(url.to_owned()),
            default_ttl,
            metrics,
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

    /// Creates a Redis cache from a base URL and raw credentials.
    ///
    /// # Errors
    ///
    /// Returns [`CacheError`] when credential injection or URL parsing fails, or Redis cannot be
    /// reached during initialization.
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
        Self::connect(&endpoint, default_ttl, metrics).await
    }

    pub(crate) async fn from_endpoint(
        endpoint: &CacheEndpoint,
        default_ttl: u64,
        metrics: CacheMetrics,
    ) -> Result<Self> {
        match endpoint {
            CacheEndpoint::Url(url) => Self::new(url, default_ttl, metrics).await,
            CacheEndpoint::Credentials {
                base_url,
                username,
                password,
            } => {
                Self::from_credentials(
                    base_url,
                    username.as_deref(),
                    password.as_deref(),
                    default_ttl,
                    metrics,
                )
                .await
            }
        }
    }

    async fn connect(
        endpoint: &aster_forge_redis::RedisEndpoint,
        default_ttl: u64,
        metrics: CacheMetrics,
    ) -> Result<Self> {
        let client = aster_forge_redis::client(endpoint)?;
        let conn =
            aster_forge_redis::connection_manager(client, REDIS_CACHE_CONNECTION_POLICY).await?;
        Ok(Self {
            inner: RedisCacheInner::new(RedisConnectionManager::new(conn), default_ttl, metrics),
        })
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
            metrics,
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

    async fn invalidate_local_prefix(&self, prefix: &str) {
        self.local.invalidate_prefix(prefix).await;
    }

    /// Runs one Redis operation under the timeout and the fallback circuit, and says why there
    /// was no answer. Most callers treat both failures alike (`.ok()`); `gcra_acquire` lets only
    /// [`RedisFailure::Unavailable`] reach the caller's fallback policy.
    async fn redis_operation<T, Fut>(
        &self,
        operation: &'static str,
        future: Fut,
    ) -> std::result::Result<T, RedisFailure>
    where
        T: Send,
        Fut: Future<Output = redis::RedisResult<T>> + Send,
    {
        let epoch = match self.availability.admit(Instant::now()) {
            Ok(epoch) => epoch,
            Err(remaining) => {
                tracing::trace!(
                    operation,
                    remaining_ms = duration_millis_u64(remaining),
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
                self.mark_redis_error(operation, &error);
                Err(if redis_error_indicates_unavailability(&error) {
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
            Ok(Err(error)) => Err(startup_check_error(command, &error)),
            Err(_) => Err(GcraStartupError::RedisUnavailable {
                command,
                error: format!(
                    "timed out after {}ms",
                    duration_millis_u64(REDIS_CACHE_OPERATION_TIMEOUT)
                ),
            }),
        }
    }

    #[cfg(test)]
    fn redis_unavailable_for(&self) -> Option<Duration> {
        self.availability.unavailable_for(Instant::now())
    }

    /// Records a success of an operation admitted in circuit `epoch`; only a success from the
    /// current epoch can close the circuit (see [`RedisAvailability::mark_success`]).
    fn mark_redis_success(&self, operation: &'static str, epoch: CircuitEpoch) {
        if self.availability.mark_success(epoch) {
            tracing::info!(operation, "redis cache recovered; closing fallback circuit");
            self.metrics.record(CacheEvent::RedisCircuitClosed);
        }
    }

    fn mark_redis_error(&self, operation: &'static str, error: &redis::RedisError) {
        if !redis_error_indicates_unavailability(error) {
            tracing::warn!(
                operation,
                error = %error,
                "redis cache command error; leaving fallback circuit closed"
            );
            self.metrics
                .record(CacheEvent::RedisCommandFailed { operation });
            return;
        }
        if self
            .availability
            .mark_failure(Instant::now(), REDIS_CACHE_FALLBACK_COOLDOWN)
        {
            self.metrics.record(CacheEvent::RedisCircuitOpened {
                reason: RedisCircuitReason::Unavailable,
            });
            tracing::warn!(
                operation,
                error = %error,
                cooldown_secs = REDIS_CACHE_FALLBACK_COOLDOWN.as_secs(),
                "redis cache unavailable; using local fallback temporarily"
            );
        } else {
            tracing::debug!(
                operation,
                error = %error,
                "redis cache operation failed while fallback circuit is already open"
            );
        }
    }

    fn mark_redis_timeout(&self, operation: &'static str) {
        if self
            .availability
            .mark_failure(Instant::now(), REDIS_CACHE_FALLBACK_COOLDOWN)
        {
            self.metrics.record(CacheEvent::RedisCircuitOpened {
                reason: RedisCircuitReason::Timeout,
            });
            tracing::warn!(
                operation,
                timeout_ms = duration_millis_u64(REDIS_CACHE_OPERATION_TIMEOUT),
                cooldown_secs = REDIS_CACHE_FALLBACK_COOLDOWN.as_secs(),
                "redis cache operation timed out; using local fallback temporarily"
            );
        } else {
            tracing::debug!(
                operation,
                timeout_ms = duration_millis_u64(REDIS_CACHE_OPERATION_TIMEOUT),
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
                self.mark_redis_success("health_check", epoch);
                Ok(())
            }
            Ok(Err(error)) => {
                self.mark_redis_error("health_check", &error);
                Err(CacheError::RedisHealthCheck(error.to_string()))
            }
            Err(_) => {
                self.mark_redis_timeout("health_check");
                Err(CacheError::RedisHealthCheckTimeout {
                    timeout_ms: REDIS_CACHE_OPERATION_TIMEOUT.as_millis(),
                })
            }
        }
    }

    async fn get_bytes(&self, key: &str) -> Option<Vec<u8>> {
        match self.redis_operation("get", self.redis.get(key)).await.ok() {
            // A successful Redis read makes Redis authoritative for this key: a local
            // shadow left by a previous outage is redundant at best and stale at worst,
            // and keeping it would resurrect never-persisted data during the next outage.
            Some(value) => {
                self.delete_local(key).await;
                value
            }
            None => self.get_local_bytes(key).await,
        }
    }

    async fn take_bytes(&self, key: &str) -> Option<Vec<u8>> {
        match self
            .redis_operation("take", self.redis.take(key))
            .await
            .ok()
        {
            Some(value) => {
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
            .redis_operation("set", self.redis.set_ex(key, value.clone(), ttl))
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
                .redis_operation("set_if_absent", self.redis.get(key))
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
                "set_if_absent",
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
            .redis_operation("increment", self.redis.increment(key, delta, ttl))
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
        // Fail fast: an old server would otherwise surface only at runtime, as a script error.
        let server = self.startup_info("server", "INFO server").await?;
        check_redis_version(&server)?;
        // `INFO`, not `CONFIG GET`: managed Redis services often disable `CONFIG`.
        let memory = self.startup_info("memory", "INFO memory").await;
        apply_redis_eviction(memory, eviction)
    }

    async fn gcra_acquire(
        &self,
        _ready: &GcraReady,
        key: &str,
        limit: GcraLimit,
        clock: &dyn Clock,
        fallback: GcraFallback,
    ) -> std::result::Result<GcraOutcome, GcraError> {
        crate::gcra::check_key(key)?;
        let redis_key = gcra_redis_key(key);
        match self
            .redis_operation(
                "gcra_acquire",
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
            Err(RedisFailure::Unavailable) => {
                self.metrics.record_gcra(GcraEvent::RedisUnavailable);
                match fallback {
                    GcraFallback::Local => {
                        tracing::warn!(
                            operation = "gcra_acquire",
                            fallback = "local",
                            "redis cache unavailable for a GCRA acquisition; using this \
                             instance's local bucket"
                        );
                        let decision = self.local.gcra_decide(key, limit, clock)?;
                        // Counted only when the local bucket decided (a refusal is a decision).
                        self.metrics.record_gcra(GcraEvent::FallbackUsed);
                        Ok(GcraOutcome::new(decision, GcraSource::LocalFallback))
                    }
                    GcraFallback::Refuse => {
                        tracing::warn!(
                            operation = "gcra_acquire",
                            fallback = "refuse",
                            "redis cache unavailable for a GCRA acquisition; refusing"
                        );
                        Err(GcraError::Unavailable)
                    }
                }
            }
        }
    }

    async fn delete(&self, key: &str) {
        self.delete_local(key).await;
        let _: Option<()> = self
            .redis_operation("delete", self.redis.delete(key))
            .await
            .ok();
    }

    async fn delete_many(&self, keys: &[String]) {
        for key in keys {
            self.delete_local(key).await;
        }
        if !keys.is_empty() {
            let _: Option<()> = self
                .redis_operation("delete_many", self.redis.delete_keys(keys))
                .await
                .ok();
        }
    }

    async fn invalidate_prefix(&self, prefix: &str) {
        self.invalidate_local_prefix(prefix).await;

        let pattern = format!("{}*", escape_scan_glob_literal(prefix));
        let mut cursor: u64 = 0;
        loop {
            let Some((next_cursor, keys)) = self
                .redis_operation(
                    "invalidate_prefix_scan",
                    self.redis.scan_prefix(cursor, &pattern),
                )
                .await
                .ok()
            else {
                break;
            };
            // Byte-API keys are UTF-8; anything else (GCRA buckets under their reserved prefix,
            // keys of other programs) is not this namespace's to delete.
            let keys: Vec<String> = keys
                .into_iter()
                .filter_map(|key| String::from_utf8(key).ok())
                .collect();
            if !keys.is_empty()
                && self
                    .redis_operation("invalidate_prefix_delete", self.redis.delete_keys(&keys))
                    .await
                    .ok()
                    .is_none()
            {
                break;
            }
            cursor = next_cursor;
            if cursor == 0 {
                break;
            }
        }
    }
}

#[async_trait]
impl CacheBackend for RedisCache {
    fn backend_name(&self) -> &'static str {
        "redis"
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
        clock: &dyn Clock,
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

    async fn invalidate_prefix(&self, prefix: &str) {
        self.inner.invalidate_prefix(prefix).await;
    }
}

/// The production GCRA script: the server clock, then the shared arithmetic.
fn gcra_script() -> String {
    format!("{GCRA_TIME_FROM_SERVER}{GCRA_BODY}")
}

/// Decodes the script's reply.
fn gcra_decision_from_reply(
    reply: Option<(i64, i64)>,
) -> std::result::Result<GcraDecision, GcraError> {
    match reply {
        Some((1, remaining)) => u32::try_from(remaining)
            .map(|remaining| GcraDecision::Allowed { remaining })
            .map_err(|_| GcraError::CorruptState),
        Some((0, micros)) => u64::try_from(micros)
            .ok()
            .filter(|micros| *micros > 0)
            .map(|micros| GcraDecision::Limited {
                retry_after: Duration::from_micros(micros),
            })
            .ok_or(GcraError::CorruptState),
        Some((2, _)) => Err(GcraError::ClockOutOfRange),
        _ => Err(GcraError::CorruptState),
    }
}

/// Checks `INFO server` for Redis 5.0 or later.
fn check_redis_version(info: &str) -> std::result::Result<(), GcraStartupError> {
    let found = info
        .lines()
        .find_map(|line| line.trim().strip_prefix("redis_version:"))
        .map(str::trim)
        .ok_or(GcraStartupError::RedisVersionUnknown {
            required: MIN_REDIS_VERSION_TEXT,
        })?;
    let mut parts = found.split('.').map(str::parse::<u32>);
    let (Some(Ok(major)), Some(Ok(minor))) = (parts.next(), parts.next()) else {
        return Err(GcraStartupError::RedisVersionUnknown {
            required: MIN_REDIS_VERSION_TEXT,
        });
    };
    if (major, minor) < MIN_REDIS_VERSION {
        return Err(GcraStartupError::RedisVersionUnsupported {
            found: found.to_string(),
            required: MIN_REDIS_VERSION_TEXT,
        });
    }
    Ok(())
}

/// Redis's eviction setting, as `INFO memory` reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RedisEviction {
    maxmemory: u64,
    policy: String,
}

impl RedisEviction {
    /// Whether Redis keeps every key until it expires: no memory limit, or a limit that makes
    /// writes fail instead of evicting.
    fn keeps_keys(&self) -> bool {
        self.maxmemory == 0 || self.policy == "noeviction"
    }
}

/// Reads `maxmemory` and `maxmemory_policy` from `INFO memory`; the error names the field that is
/// missing or unreadable.
fn parse_redis_eviction(info: &str) -> std::result::Result<RedisEviction, &'static str> {
    let field = |name: &str| {
        info.lines().find_map(|line| {
            let (key, value) = line.trim().split_once(':')?;
            (key == name).then(|| value.trim())
        })
    };
    let maxmemory = field("maxmemory")
        .and_then(|value| value.parse::<u64>().ok())
        .ok_or("maxmemory")?;
    let policy = field("maxmemory_policy")
        .filter(|value| !value.is_empty())
        .ok_or("maxmemory_policy")?;
    Ok(RedisEviction {
        maxmemory,
        policy: policy.to_string(),
    })
}

/// The error of a startup check command: an outage (unreachable, timed out, transient) is
/// [`GcraStartupError::RedisUnavailable`]; anything else Redis answers with (an ACL `NOPERM`, a
/// renamed command) is [`GcraStartupError::RedisCheckRefused`]. Both refuse to start.
fn startup_check_error(command: &'static str, error: &redis::RedisError) -> GcraStartupError {
    if redis_error_indicates_unavailability(error) {
        GcraStartupError::RedisUnavailable {
            command,
            error: error.to_string(),
        }
    } else {
        GcraStartupError::RedisCheckRefused {
            command,
            error: error.to_string(),
        }
    }
}

/// Applies the product's [`RedisEvictionPolicy`] to the `INFO memory` reply, or to its failure
/// (an ACL may allow `INFO server` but not `INFO memory`): `RequireNoEviction` refuses to start,
/// `AcceptEvictionRisk` warns once and goes on.
fn apply_redis_eviction(
    info: std::result::Result<String, GcraStartupError>,
    choice: RedisEvictionPolicy,
) -> std::result::Result<(), GcraStartupError> {
    match (info, choice) {
        (Ok(info), choice) => check_redis_eviction(&info, choice),
        (Err(error), RedisEvictionPolicy::RequireNoEviction) => Err(error),
        (Err(error), RedisEvictionPolicy::AcceptEvictionRisk) => {
            tracing::warn!(
                error = %error,
                "GCRA rate limits could not read INFO memory (redis_eviction = \
                 \"accept_eviction_risk\"): if Redis evicts, an evicted GCRA bucket starts full \
                 again and may admit up to its burst of extra attempts"
            );
            Ok(())
        }
    }
}

/// Applies the product's [`RedisEvictionPolicy`] to `INFO memory` at startup: refuse, or warn
/// once.
fn check_redis_eviction(
    info: &str,
    choice: RedisEvictionPolicy,
) -> std::result::Result<(), GcraStartupError> {
    let observed = parse_redis_eviction(info);
    match choice {
        RedisEvictionPolicy::RequireNoEviction => {
            let eviction =
                observed.map_err(|field| GcraStartupError::RedisEvictionUnknown { field })?;
            if eviction.keeps_keys() {
                Ok(())
            } else {
                Err(GcraStartupError::RedisEvictionUnsafe {
                    maxmemory: eviction.maxmemory,
                    policy: eviction.policy,
                })
            }
        }
        RedisEvictionPolicy::AcceptEvictionRisk => {
            match observed {
                Ok(eviction) if eviction.keeps_keys() => {}
                Ok(eviction) => tracing::warn!(
                    maxmemory = eviction.maxmemory,
                    maxmemory_policy = %eviction.policy,
                    "Redis may evict GCRA buckets (redis_eviction = \"accept_eviction_risk\"): an \
                     evicted bucket starts full again and may admit up to its burst of extra \
                     attempts"
                ),
                Err(field) => tracing::warn!(
                    field,
                    "GCRA rate limits could not read the eviction setting from INFO memory \
                     (redis_eviction = \"accept_eviction_risk\"): if Redis evicts, an evicted \
                     GCRA bucket starts full again and may admit up to its burst of extra \
                     attempts"
                ),
            }
            Ok(())
        }
    }
}

fn duration_millis_u64(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Returns whether a Redis error indicates the server is unreachable or in a transient
/// state, as opposed to a deterministic command, data, or configuration error that a
/// fallback circuit cannot fix.
fn redis_error_indicates_unavailability(error: &redis::RedisError) -> bool {
    match error.kind() {
        redis::ErrorKind::Io | redis::ErrorKind::ClusterConnectionNotFound => true,
        redis::ErrorKind::Server(kind) => matches!(
            kind,
            redis::ServerErrorKind::BusyLoading
                | redis::ServerErrorKind::TryAgain
                | redis::ServerErrorKind::ClusterDown
                | redis::ServerErrorKind::MasterDown
                | redis::ServerErrorKind::ReadOnly
        ),
        _ => false,
    }
}

/// Why a Redis operation gave no answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RedisFailure {
    /// The circuit is open, the connection failed or timed out, or the server is in a transient
    /// state: what the fallback circuit and a caller's fallback policy exist for.
    Unavailable,
    /// A deterministic command or data error (WRONGTYPE, NOPERM, a script error): retrying
    /// elsewhere would not fix it.
    Command,
}

/// The fallback circuit. While `Open`, operations skip Redis; once the cooldown expires the
/// circuit is `Probing`: operations reach Redis again, but it only counts as closed when one
/// succeeds. Each outage therefore reports one opening and one closing, whether it ends on the
/// first probe or after several.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum CircuitState {
    #[default]
    Closed,
    Open {
        until: Instant,
    },
    Probing,
}

/// Which opening of the circuit an operation was admitted under. Every opening starts a new
/// epoch, so the answer to a request sent before it cannot close it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CircuitEpoch(u64);

#[derive(Default)]
struct RedisAvailability {
    state: Mutex<(CircuitState, u64)>,
}

impl RedisAvailability {
    /// How long operations still skip Redis; `None` once they may reach it.
    #[cfg(test)]
    fn unavailable_for(&self, now: Instant) -> Option<Duration> {
        self.admit(now).err()
    }

    /// Admits an operation to Redis, returning the epoch it runs in, or how long the circuit
    /// stays open.
    fn admit(&self, now: Instant) -> std::result::Result<CircuitEpoch, Duration> {
        let mut guard = self.lock_state();
        let (state, epoch) = &mut *guard;
        match *state {
            CircuitState::Open { until } if until > now => Err(until.duration_since(now)),
            CircuitState::Open { .. } => {
                *state = CircuitState::Probing;
                Ok(CircuitEpoch(*epoch))
            }
            CircuitState::Closed | CircuitState::Probing => Ok(CircuitEpoch(*epoch)),
        }
    }

    /// Opens (or reopens) the circuit for `cooldown` and starts a new epoch; `true` only when it
    /// was closed, so an outage reports one opening however many operations fail.
    fn mark_failure(&self, now: Instant, cooldown: Duration) -> bool {
        let mut guard = self.lock_state();
        let (state, epoch) = &mut *guard;
        let was_closed = *state == CircuitState::Closed;
        *state = CircuitState::Open {
            until: now.checked_add(cooldown).unwrap_or(now),
        };
        *epoch = epoch.wrapping_add(1);
        was_closed
    }

    /// Closes the circuit after a success admitted in `admitted`; `true` only when that closed
    /// an open or probing circuit, so recovery reports once. A success admitted before the
    /// latest opening is stale (its request may have left before the outage) and changes
    /// nothing: its caller still gets the answer, but the circuit keeps its cooldown.
    fn mark_success(&self, admitted: CircuitEpoch) -> bool {
        let mut guard = self.lock_state();
        let (state, epoch) = &mut *guard;
        if admitted.0 != *epoch {
            return false;
        }
        std::mem::take(state) != CircuitState::Closed
    }

    /// The current epoch, for tests that close the circuit by hand.
    #[cfg(test)]
    fn epoch(&self) -> CircuitEpoch {
        CircuitEpoch(self.lock_state().1)
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, (CircuitState, u64)> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CacheBackend, REDIS_CACHE_FALLBACK_COOLDOWN, RedisAvailability, RedisCacheInner,
        RedisClient, escape_scan_glob_literal,
    };
    use async_trait::async_trait;
    use std::collections::HashMap;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    };
    use std::time::{Duration, Instant};
    use tokio::time::sleep;

    #[derive(Default)]
    struct FakeRedisClient {
        entries: Mutex<HashMap<String, Vec<u8>>>,
        /// GCRA buckets, keyed by the raw (prefixed) Redis key.
        gcra_buckets: Mutex<HashMap<Vec<u8>, u64>>,
        /// The fake server clock, in microseconds since the epoch.
        server_now: AtomicU64,
        gcra_calls: AtomicUsize,
        scan_pages: Mutex<HashMap<u64, Vec<String>>>,
        fail_operations: AtomicBool,
        fail_command_errors: AtomicBool,
        next_scan_cursor: AtomicU64,
        get_calls: AtomicUsize,
        take_calls: AtomicUsize,
        set_calls: AtomicUsize,
        set_nx_calls: AtomicUsize,
        increment_calls: AtomicUsize,
        delete_calls: AtomicUsize,
        scan_calls: AtomicUsize,
        delete_keys_calls: AtomicUsize,
        ping_calls: AtomicUsize,
        /// `PING` answers only after the operation timeout.
        hang_pings: AtomicBool,
        /// Scripted `INFO` replies by section; a missing section answers like a Redis 7 that
        /// does not evict.
        info_replies: Mutex<HashMap<&'static str, FakeInfo>>,
    }

    /// A scripted `INFO` reply.
    #[derive(Clone)]
    enum FakeInfo {
        Reply(String),
        /// An ACL `NOPERM`.
        Denied,
        /// A dropped connection.
        Dropped,
        /// No answer before the operation timeout.
        Hangs,
    }

    impl FakeRedisClient {
        fn set_fail_operations(&self, fail: bool) {
            self.fail_operations.store(fail, Ordering::SeqCst);
        }

        fn script_info(&self, section: &'static str, reply: FakeInfo) {
            self.info_replies
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(section, reply);
        }

        fn set_fail_command_errors(&self, fail: bool) {
            self.fail_command_errors.store(fail, Ordering::SeqCst);
        }

        fn insert(&self, key: &str, value: &[u8]) {
            self.entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(key.to_string(), value.to_vec());
        }

        fn contains_key(&self, key: &str) -> bool {
            self.entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains_key(key)
        }

        fn get_call_count(&self) -> usize {
            self.get_calls.load(Ordering::SeqCst)
        }

        fn take_call_count(&self) -> usize {
            self.take_calls.load(Ordering::SeqCst)
        }

        fn set_call_count(&self) -> usize {
            self.set_calls.load(Ordering::SeqCst)
        }

        fn set_nx_call_count(&self) -> usize {
            self.set_nx_calls.load(Ordering::SeqCst)
        }

        fn increment_call_count(&self) -> usize {
            self.increment_calls.load(Ordering::SeqCst)
        }

        fn gcra_call_count(&self) -> usize {
            self.gcra_calls.load(Ordering::SeqCst)
        }

        fn delete_call_count(&self) -> usize {
            self.delete_calls.load(Ordering::SeqCst)
        }

        fn scan_call_count(&self) -> usize {
            self.scan_calls.load(Ordering::SeqCst)
        }

        fn delete_keys_call_count(&self) -> usize {
            self.delete_keys_calls.load(Ordering::SeqCst)
        }

        fn ping_call_count(&self) -> usize {
            self.ping_calls.load(Ordering::SeqCst)
        }

        fn maybe_fail(&self) -> redis::RedisResult<()> {
            if self.fail_operations.load(Ordering::SeqCst) {
                Err(redis::RedisError::from((
                    redis::ErrorKind::Io,
                    "fake redis unavailable",
                )))
            } else if self.fail_command_errors.load(Ordering::SeqCst) {
                Err(redis::RedisError::from((
                    redis::ErrorKind::Server(redis::ServerErrorKind::ResponseError),
                    "ERR invalid expire time in 'setex' command",
                )))
            } else {
                Ok(())
            }
        }
    }

    #[async_trait]
    impl RedisClient for Arc<FakeRedisClient> {
        async fn get(&self, key: &str) -> redis::RedisResult<Option<Vec<u8>>> {
            self.get_calls.fetch_add(1, Ordering::SeqCst);
            self.maybe_fail()?;
            Ok(self
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(key)
                .cloned())
        }

        async fn take(&self, key: &str) -> redis::RedisResult<Option<Vec<u8>>> {
            self.take_calls.fetch_add(1, Ordering::SeqCst);
            self.maybe_fail()?;
            Ok(self
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(key))
        }

        async fn set_ex(&self, key: &str, value: Vec<u8>, _ttl: u64) -> redis::RedisResult<()> {
            self.set_calls.fetch_add(1, Ordering::SeqCst);
            self.maybe_fail()?;
            self.entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(key.to_string(), value);
            Ok(())
        }

        async fn set_nx_ex(
            &self,
            key: &str,
            value: Vec<u8>,
            _ttl: u64,
        ) -> redis::RedisResult<Option<String>> {
            self.set_nx_calls.fetch_add(1, Ordering::SeqCst);
            self.maybe_fail()?;
            let mut entries = self
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if entries.contains_key(key) {
                Ok(None)
            } else {
                entries.insert(key.to_string(), value);
                Ok(Some("OK".to_string()))
            }
        }

        async fn increment(
            &self,
            key: &str,
            delta: u64,
            ttl: u64,
        ) -> redis::RedisResult<Option<Vec<u8>>> {
            self.increment_calls.fetch_add(1, Ordering::SeqCst);
            self.maybe_fail()?;
            let mut entries = self
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let current = match entries.get(key) {
                Some(value) => match crate::parse_counter(value) {
                    Some(counter) => Some(counter),
                    None => return Ok(None),
                },
                None => None,
            };
            let Some(next) = current
                .unwrap_or(0)
                .checked_add(delta)
                .filter(|next| *next <= crate::MAX_COUNTER_VALUE)
            else {
                return Ok(None);
            };
            if current.is_none() && ttl == 0 {
                entries.remove(key);
            } else {
                entries.insert(key.to_string(), next.to_string().into_bytes());
            }
            Ok(Some(next.to_string().into_bytes()))
        }

        async fn gcra(
            &self,
            key: &[u8],
            period_micros: u64,
            burst: u32,
        ) -> redis::RedisResult<Option<(i64, i64)>> {
            self.gcra_calls.fetch_add(1, Ordering::SeqCst);
            self.maybe_fail()?;
            assert!(key.starts_with(super::GCRA_KEY_PREFIX));
            let limit = crate::GcraLimit::new(
                Duration::from_micros(period_micros),
                std::num::NonZeroU32::new(burst).expect("a validated burst"),
            )
            .expect("a validated limit");
            let now = self.server_now.load(Ordering::SeqCst);
            let mut buckets = self
                .gcra_buckets
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let stored = buckets.get(key).copied().filter(|tat| *tat > now);
            let Some(step) = crate::gcra::step(stored, now, limit) else {
                return Ok(None);
            };
            Ok(Some(match (step.decision, step.new_tat) {
                (crate::GcraDecision::Allowed { remaining }, Some(new_tat)) => {
                    buckets.insert(key.to_vec(), new_tat);
                    (1, i64::from(remaining))
                }
                (crate::GcraDecision::Limited { retry_after }, None) => (
                    0,
                    i64::try_from(retry_after.as_micros()).expect("below 2^53"),
                ),
                other => panic!("inconsistent GCRA step {other:?}"),
            }))
        }

        async fn delete(&self, key: &str) -> redis::RedisResult<()> {
            self.delete_calls.fetch_add(1, Ordering::SeqCst);
            self.maybe_fail()?;
            self.entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(key);
            Ok(())
        }

        async fn scan_prefix(
            &self,
            cursor: u64,
            pattern: &str,
        ) -> redis::RedisResult<(u64, Vec<Vec<u8>>)> {
            const PAGE_SIZE: usize = 2;

            self.scan_calls.fetch_add(1, Ordering::SeqCst);
            self.maybe_fail()?;
            let prefix = pattern
                .strip_suffix('*')
                .expect("prefix invalidation should scan a trailing-star pattern");
            let mut keys = if cursor == 0 {
                let mut keys: Vec<String> = self
                    .entries
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .keys()
                    .filter(|key| key.starts_with(prefix))
                    .cloned()
                    .collect();
                keys.sort();
                keys
            } else {
                self.scan_pages
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&cursor)
                    .unwrap_or_default()
            };
            if keys.is_empty() {
                return Ok((0, Vec::new()));
            }
            let page_len = PAGE_SIZE.min(keys.len());
            let remaining = keys.split_off(page_len);
            let page = keys;
            let next_cursor = if remaining.is_empty() {
                0
            } else {
                let next_cursor = self.next_scan_cursor.fetch_add(1, Ordering::SeqCst) + 1;
                self.scan_pages
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(next_cursor, remaining);
                next_cursor
            };
            Ok((
                next_cursor,
                page.into_iter().map(String::into_bytes).collect(),
            ))
        }

        async fn delete_keys(&self, keys: &[String]) -> redis::RedisResult<()> {
            self.delete_keys_calls.fetch_add(1, Ordering::SeqCst);
            self.maybe_fail()?;
            let mut entries = self
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for key in keys {
                entries.remove(key);
            }
            Ok(())
        }

        async fn ping(&self) -> redis::RedisResult<String> {
            self.ping_calls.fetch_add(1, Ordering::SeqCst);
            if self.hang_pings.load(Ordering::SeqCst) {
                sleep(super::REDIS_CACHE_OPERATION_TIMEOUT * 2).await;
            }
            self.maybe_fail()?;
            Ok("PONG".to_string())
        }

        async fn info(&self, section: &'static str) -> redis::RedisResult<String> {
            let scripted = self
                .info_replies
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(section)
                .cloned();
            match scripted {
                Some(FakeInfo::Reply(reply)) => Ok(reply),
                Some(FakeInfo::Denied) => Err(redis::RedisError::from((
                    redis::ErrorKind::Server(redis::ServerErrorKind::NoPerm),
                    "NOPERM",
                    "User cache has no permissions to run the 'info' command".to_string(),
                ))),
                Some(FakeInfo::Dropped) => Err(redis::RedisError::from(std::io::Error::from(
                    std::io::ErrorKind::ConnectionReset,
                ))),
                Some(FakeInfo::Hangs) => {
                    sleep(super::REDIS_CACHE_OPERATION_TIMEOUT * 2).await;
                    Ok(String::new())
                }
                None if section == "server" => {
                    Ok("# Server\r\nredis_version:7.2.4\r\n".to_string())
                }
                None => {
                    Ok("# Memory\r\nmaxmemory:0\r\nmaxmemory_policy:noeviction\r\n".to_string())
                }
            }
        }
    }

    fn cache_with_fake_redis(
        default_ttl: u64,
    ) -> (RedisCacheInner<Arc<FakeRedisClient>>, Arc<FakeRedisClient>) {
        let redis = Arc::new(FakeRedisClient::default());
        (
            RedisCacheInner::new(redis.clone(), default_ttl, crate::CacheMetrics::disabled()),
            redis,
        )
    }

    fn open_fallback_circuit<R: RedisClient>(cache: &RedisCacheInner<R>) {
        assert!(
            cache
                .availability
                .mark_failure(Instant::now(), REDIS_CACHE_FALLBACK_COOLDOWN)
        );
    }

    #[test]
    fn redis_availability_skips_until_cooldown_expires() {
        let availability = RedisAvailability::default();
        let now = Instant::now();

        assert!(availability.unavailable_for(now).is_none());
        assert!(availability.mark_failure(now, Duration::from_secs(5)));
        assert_eq!(
            availability.unavailable_for(now + Duration::from_secs(2)),
            Some(Duration::from_secs(3))
        );
        assert!(
            availability
                .unavailable_for(now + Duration::from_secs(6))
                .is_none()
        );
    }

    #[test]
    fn redis_availability_reports_recovery_once() {
        let availability = RedisAvailability::default();
        let now = Instant::now();

        assert!(availability.mark_failure(now, Duration::from_secs(5)));
        let epoch = availability.epoch();
        assert!(availability.mark_success(epoch));
        assert!(!availability.mark_success(epoch));
    }

    #[test]
    fn redis_availability_repeated_failures_only_report_transition_once() {
        let availability = RedisAvailability::default();
        let now = Instant::now();

        assert!(availability.mark_failure(now, Duration::from_secs(5)));
        assert!(!availability.mark_failure(now + Duration::from_secs(1), Duration::from_secs(5)));
    }

    #[tokio::test]
    async fn fallback_set_and_get_round_trip_while_circuit_is_open() {
        let (cache, redis) = cache_with_fake_redis(60);
        open_fallback_circuit(&cache);

        cache.set_bytes("ticket", b"local".to_vec(), Some(60)).await;

        assert_eq!(cache.get_bytes("ticket").await, Some(b"local".to_vec()));
        assert_eq!(
            redis.set_call_count(),
            0,
            "circuit-open set should skip Redis"
        );
        assert_eq!(
            redis.get_call_count(),
            0,
            "circuit-open get should skip Redis"
        );
    }

    #[tokio::test]
    async fn failed_redis_set_stores_value_in_local_fallback() {
        let (cache, redis) = cache_with_fake_redis(60);
        redis.set_fail_operations(true);

        cache
            .set_bytes("session", b"fallback".to_vec(), Some(60))
            .await;

        assert_eq!(redis.set_call_count(), 1);
        assert_eq!(cache.get_bytes("session").await, Some(b"fallback".to_vec()));
        assert_eq!(
            redis.get_call_count(),
            0,
            "first failed set opens the circuit, so later get should skip Redis"
        );
    }

    #[tokio::test]
    async fn redis_miss_does_not_return_stale_local_value_when_redis_is_available() {
        let (cache, redis) = cache_with_fake_redis(60);
        open_fallback_circuit(&cache);
        cache
            .set_bytes("snapshot", b"stale-local".to_vec(), Some(60))
            .await;
        redis.set_fail_operations(false);
        cache.availability.mark_success(cache.availability.epoch());

        assert_eq!(cache.get_bytes("snapshot").await, None);
        assert_eq!(redis.get_call_count(), 1);
    }

    #[tokio::test]
    async fn successful_redis_get_clears_local_shadow_so_it_cannot_resurrect() {
        let (cache, redis) = cache_with_fake_redis(60);
        // Outage: the write lands only in the local fallback.
        open_fallback_circuit(&cache);
        cache
            .set_bytes("snapshot", b"local-only".to_vec(), Some(60))
            .await;
        redis.set_fail_operations(false);
        cache.availability.mark_success(cache.availability.epoch());

        // Redis answers with a miss: the shadow must be deleted, not just bypassed.
        assert_eq!(cache.get_bytes("snapshot").await, None);
        assert_eq!(cache.local.get_bytes("snapshot").await, None);

        // The next outage must not resurrect the never-persisted value.
        open_fallback_circuit(&cache);
        assert_eq!(cache.get_bytes("snapshot").await, None);
    }

    #[tokio::test]
    async fn successful_redis_hit_clears_divergent_local_shadow() {
        let (cache, redis) = cache_with_fake_redis(60);
        redis.insert("profile", b"redis-value");
        open_fallback_circuit(&cache);
        cache
            .set_bytes("profile", b"local-shadow".to_vec(), Some(60))
            .await;
        redis.set_fail_operations(false);
        cache.availability.mark_success(cache.availability.epoch());

        assert_eq!(
            cache.get_bytes("profile").await,
            Some(b"redis-value".to_vec())
        );
        assert_eq!(cache.local.get_bytes("profile").await, None);
    }

    #[tokio::test]
    async fn successful_redis_set_clears_local_fallback_shadow() {
        let (cache, redis) = cache_with_fake_redis(60);
        open_fallback_circuit(&cache);
        cache
            .set_bytes("profile", b"local-shadow".to_vec(), Some(60))
            .await;
        cache.availability.mark_success(cache.availability.epoch());

        cache
            .set_bytes("profile", b"redis-value".to_vec(), Some(60))
            .await;

        assert_eq!(redis.set_call_count(), 1);
        assert!(redis.contains_key("profile"));
        assert_eq!(cache.local.get_bytes("profile").await, None);
        assert_eq!(
            cache.get_bytes("profile").await,
            Some(b"redis-value".to_vec())
        );
    }

    #[tokio::test]
    async fn take_bytes_consumes_redis_entry_atomically() {
        let (cache, redis) = cache_with_fake_redis(60);
        redis.insert("challenge", b"value");

        assert_eq!(cache.take_bytes("challenge").await, Some(b"value".to_vec()));
        assert_eq!(cache.take_bytes("challenge").await, None);
        assert!(!redis.contains_key("challenge"));
        assert_eq!(redis.take_call_count(), 2);
        assert_eq!(
            redis.get_call_count(),
            0,
            "take should not read through a separate GET"
        );
    }

    #[tokio::test]
    async fn take_bytes_consumes_local_fallback_when_circuit_is_open() {
        let (cache, redis) = cache_with_fake_redis(60);
        open_fallback_circuit(&cache);
        cache
            .set_bytes("challenge", b"local".to_vec(), Some(60))
            .await;

        assert_eq!(cache.take_bytes("challenge").await, Some(b"local".to_vec()));
        assert_eq!(cache.take_bytes("challenge").await, None);
        assert_eq!(
            redis.take_call_count(),
            0,
            "circuit-open take should skip Redis"
        );
    }

    #[tokio::test]
    async fn take_bytes_falls_back_to_local_without_dropping_value_on_redis_failure() {
        let (cache, redis) = cache_with_fake_redis(60);
        open_fallback_circuit(&cache);
        cache
            .set_bytes("challenge", b"local".to_vec(), Some(60))
            .await;
        cache.availability.mark_success(cache.availability.epoch());
        redis.set_fail_operations(true);

        assert_eq!(cache.take_bytes("challenge").await, Some(b"local".to_vec()));
        assert_eq!(cache.take_bytes("challenge").await, None);
        assert_eq!(redis.take_call_count(), 1);
    }

    #[tokio::test]
    async fn fallback_set_if_absent_stores_value_and_rejects_second_insert() {
        let (cache, redis) = cache_with_fake_redis(60);
        open_fallback_circuit(&cache);

        assert!(
            cache
                .set_bytes_if_absent("nonce", b"first".to_vec(), Some(60))
                .await
        );
        assert!(
            !cache
                .set_bytes_if_absent("nonce", b"second".to_vec(), Some(60))
                .await
        );

        assert_eq!(cache.get_bytes("nonce").await, Some(b"first".to_vec()));
        assert_eq!(redis.set_nx_call_count(), 0);
    }

    #[tokio::test]
    async fn fallback_set_if_absent_is_atomic_for_concurrent_callers() {
        let (cache, redis) = cache_with_fake_redis(60);
        open_fallback_circuit(&cache);
        let cache = Arc::new(cache);
        let mut tasks = Vec::new();

        for index in 0..32 {
            let cache = cache.clone();
            tasks.push(tokio::spawn(async move {
                cache
                    .set_bytes_if_absent(
                        "concurrent-nonce",
                        format!("value-{index}").into_bytes(),
                        Some(60),
                    )
                    .await
            }));
        }

        let inserted = futures::future::join_all(tasks)
            .await
            .into_iter()
            .map(|result| result.expect("fallback reservation task should not panic"))
            .filter(|inserted| *inserted)
            .count();

        assert_eq!(inserted, 1);
        assert!(cache.get_bytes("concurrent-nonce").await.is_some());
        assert_eq!(redis.set_nx_call_count(), 0);
    }

    #[tokio::test]
    async fn fallback_entries_respect_zero_ttl_boundary() {
        let (cache, _redis) = cache_with_fake_redis(60);
        open_fallback_circuit(&cache);

        cache.set_bytes("expired", b"value".to_vec(), Some(0)).await;
        assert_eq!(cache.get_bytes("expired").await, None);

        assert!(
            cache
                .set_bytes_if_absent("zero-nonce", b"first".to_vec(), Some(0))
                .await
        );
        assert_eq!(cache.get_bytes("zero-nonce").await, None);
        assert!(
            cache
                .set_bytes_if_absent("zero-nonce", b"second".to_vec(), Some(0))
                .await
        );
    }

    #[tokio::test]
    async fn fallback_entries_expire_after_configured_ttl() {
        let (cache, _redis) = cache_with_fake_redis(60);
        open_fallback_circuit(&cache);

        cache
            .set_bytes("short-lived", b"value".to_vec(), Some(1))
            .await;
        assert_eq!(
            cache.get_bytes("short-lived").await,
            Some(b"value".to_vec())
        );

        sleep(Duration::from_millis(1_100)).await;

        assert_eq!(cache.get_bytes("short-lived").await, None);
    }

    #[tokio::test]
    async fn delete_clears_local_fallback_even_when_redis_is_unavailable() {
        let (cache, redis) = cache_with_fake_redis(60);
        open_fallback_circuit(&cache);
        cache
            .set_bytes("delete-me", b"value".to_vec(), Some(60))
            .await;

        cache.delete("delete-me").await;

        assert_eq!(cache.get_bytes("delete-me").await, None);
        assert_eq!(
            redis.delete_call_count(),
            0,
            "circuit-open delete should skip Redis"
        );
    }

    #[tokio::test]
    async fn delete_many_removes_requested_redis_and_local_entries_in_one_batch() {
        let (cache, redis) = cache_with_fake_redis(60);
        redis.insert("remove:1", b"one");
        redis.insert("remove:2", b"two");
        redis.insert("keep", b"keep");
        open_fallback_circuit(&cache);
        cache
            .set_bytes("remove:local", b"local".to_vec(), Some(60))
            .await;
        cache.availability.mark_success(cache.availability.epoch());

        cache
            .delete_many(&[
                "remove:1".to_string(),
                "remove:2".to_string(),
                "remove:local".to_string(),
                "missing".to_string(),
            ])
            .await;
        cache.delete_many(&[]).await;

        assert!(!redis.contains_key("remove:1"));
        assert!(!redis.contains_key("remove:2"));
        assert!(redis.contains_key("keep"));
        assert_eq!(cache.local.get_bytes("remove:local").await, None);
        assert_eq!(redis.delete_keys_call_count(), 1);
    }

    #[tokio::test]
    async fn delete_many_clears_local_only_when_circuit_is_open() {
        let (cache, redis) = cache_with_fake_redis(60);
        open_fallback_circuit(&cache);
        cache
            .set_bytes("remove:local", b"local".to_vec(), Some(60))
            .await;

        cache.delete_many(&["remove:local".to_string()]).await;

        assert_eq!(cache.get_bytes("remove:local").await, None);
        assert_eq!(
            redis.delete_keys_call_count(),
            0,
            "circuit-open batch delete should skip Redis"
        );
    }

    #[test]
    fn escape_scan_glob_literal_escapes_redis_glob_metacharacters() {
        assert_eq!(escape_scan_glob_literal("plain:prefix:"), "plain:prefix:");
        assert_eq!(escape_scan_glob_literal("a*b"), "a\\*b");
        assert_eq!(escape_scan_glob_literal("a?b"), "a\\?b");
        assert_eq!(escape_scan_glob_literal("[ab]"), "\\[ab\\]");
        assert_eq!(escape_scan_glob_literal("a\\b"), "a\\\\b");
        // The backslash must be doubled first, or an input backslash would end up
        // escaping one of the escape sequences we add afterwards.
        assert_eq!(escape_scan_glob_literal("\\*"), "\\\\\\*");
    }

    #[tokio::test]
    async fn invalidate_prefix_clears_local_fallback_even_when_redis_is_unavailable() {
        let (cache, redis) = cache_with_fake_redis(60);
        open_fallback_circuit(&cache);
        cache.set_bytes("folder:1", b"one".to_vec(), Some(60)).await;
        cache.set_bytes("folder:2", b"two".to_vec(), Some(60)).await;
        cache.set_bytes("other:1", b"keep".to_vec(), Some(60)).await;

        cache.invalidate_prefix("folder:").await;

        assert_eq!(cache.get_bytes("folder:1").await, None);
        assert_eq!(cache.get_bytes("folder:2").await, None);
        assert_eq!(cache.get_bytes("other:1").await, Some(b"keep".to_vec()));
        assert_eq!(
            redis.scan_call_count(),
            0,
            "circuit-open prefix invalidation should skip Redis"
        );
    }

    #[tokio::test]
    async fn invalidate_prefix_deletes_matching_redis_keys_and_local_shadow() {
        let (cache, redis) = cache_with_fake_redis(60);
        redis.insert("folder:1", b"one");
        redis.insert("folder:2", b"two");
        redis.insert("other:1", b"keep");
        open_fallback_circuit(&cache);
        cache
            .set_bytes("folder:local", b"local".to_vec(), Some(60))
            .await;
        cache.availability.mark_success(cache.availability.epoch());

        cache.invalidate_prefix("folder:").await;

        assert!(!redis.contains_key("folder:1"));
        assert!(!redis.contains_key("folder:2"));
        assert!(redis.contains_key("other:1"));
        assert_eq!(cache.local.get_bytes("folder:local").await, None);
        assert_eq!(redis.scan_call_count(), 1);
        assert_eq!(redis.delete_keys_call_count(), 1);
    }

    #[tokio::test]
    async fn invalidate_prefix_scans_and_deletes_multiple_redis_pages() {
        let (cache, redis) = cache_with_fake_redis(60);
        for index in 0..5 {
            redis.insert(&format!("folder:{index}"), b"value");
        }
        redis.insert("other:1", b"keep");

        cache.invalidate_prefix("folder:").await;

        for index in 0..5 {
            assert!(!redis.contains_key(&format!("folder:{index}")));
        }
        assert!(redis.contains_key("other:1"));
        assert_eq!(redis.scan_call_count(), 3);
        assert_eq!(redis.delete_keys_call_count(), 3);
    }

    #[tokio::test]
    async fn health_check_reports_fallback_without_pinging_redis_while_circuit_is_open() {
        let (cache, redis) = cache_with_fake_redis(60);
        open_fallback_circuit(&cache);

        let error = cache
            .health_check()
            .await
            .expect_err("open fallback circuit should report degraded Redis health");

        assert!(
            error
                .to_string()
                .contains("redis cache is in fallback mode")
        );
        assert_eq!(redis.ping_call_count(), 0);
    }

    #[tokio::test]
    async fn increment_counts_in_redis_and_clears_a_local_shadow() {
        let (cache, redis) = cache_with_fake_redis(60);
        // A shadow left in the local fallback by an earlier outage.
        cache.local.increment("counter", 7, Some(60)).await;

        assert_eq!(cache.increment("counter", 1, Some(60)).await, Some(1));
        assert_eq!(cache.increment("counter", 2, Some(60)).await, Some(3));
        assert_eq!(redis.increment_call_count(), 2);
        assert_eq!(cache.local.get_bytes("counter").await, None);
        assert!(cache.redis_unavailable_for().is_none());
    }

    #[tokio::test]
    async fn increment_counts_locally_while_the_circuit_is_open() {
        let (cache, redis) = cache_with_fake_redis(60);
        open_fallback_circuit(&cache);

        for expected in 1..=3 {
            assert_eq!(
                cache.increment("counter", 1, Some(60)).await,
                Some(expected)
            );
        }
        assert_eq!(
            redis.increment_call_count(),
            0,
            "Redis is skipped while open"
        );
        assert_eq!(cache.get_bytes("counter").await, Some(b"3".to_vec()));
    }

    #[tokio::test]
    async fn increment_falls_back_locally_and_opens_the_circuit_when_redis_is_unreachable() {
        let (cache, redis) = cache_with_fake_redis(60);
        redis.set_fail_operations(true);

        assert_eq!(cache.increment("counter", 1, Some(60)).await, Some(1));
        assert!(cache.redis_unavailable_for().is_some());
        assert_eq!(cache.increment("counter", 1, Some(60)).await, Some(2));
        assert_eq!(
            redis.increment_call_count(),
            1,
            "the open circuit skips Redis"
        );
        assert!(!redis.contains_key("counter"));
    }

    #[tokio::test]
    async fn increment_command_error_falls_back_for_that_call_without_opening_the_circuit() {
        let (cache, redis) = cache_with_fake_redis(60);
        redis.set_fail_command_errors(true);

        assert_eq!(cache.increment("counter", 1, Some(60)).await, Some(1));
        assert!(cache.redis_unavailable_for().is_none());
        assert_eq!(redis.increment_call_count(), 1);

        redis.set_fail_command_errors(false);
        // Redis answers again and is authoritative; the local shadow is dropped.
        assert_eq!(cache.increment("counter", 1, Some(60)).await, Some(1));
        assert_eq!(cache.local.get_bytes("counter").await, None);
    }

    #[tokio::test]
    async fn increment_rejected_by_redis_does_not_fall_back() {
        let (cache, redis) = cache_with_fake_redis(60);
        redis.insert("counter", b"not a number");

        assert_eq!(cache.increment("counter", 1, Some(60)).await, None);
        assert!(cache.redis_unavailable_for().is_none());
        assert_eq!(
            cache.local.get_bytes("counter").await,
            None,
            "a rejected value is not a reason to count elsewhere"
        );
    }

    #[tokio::test]
    async fn increment_rejects_oversized_deltas_without_contacting_redis() {
        let (cache, redis) = cache_with_fake_redis(60);
        for delta in [crate::MAX_COUNTER_VALUE + 1, u64::MAX] {
            assert_eq!(cache.increment("counter", delta, Some(60)).await, None);
        }
        assert_eq!(redis.increment_call_count(), 0);
        open_fallback_circuit(&cache);
        assert_eq!(cache.increment("counter", u64::MAX, Some(60)).await, None);
        assert_eq!(cache.local.get_bytes("counter").await, None);
    }

    #[tokio::test]
    async fn increment_with_zero_ttl_uses_the_same_contract_in_the_fallback() {
        let (cache, _redis) = cache_with_fake_redis(60);
        open_fallback_circuit(&cache);
        assert_eq!(cache.increment("counter", 4, Some(0)).await, Some(4));
        assert_eq!(cache.get_bytes("counter").await, None);
        let (zero_default, _redis) = cache_with_fake_redis(0);
        open_fallback_circuit(&zero_default);
        assert_eq!(zero_default.increment("counter", 4, None).await, Some(4));
        assert_eq!(zero_default.get_bytes("counter").await, None);
    }

    #[tokio::test]
    async fn zero_ttl_set_deletes_key_instead_of_issuing_set_ex() {
        let (cache, redis) = cache_with_fake_redis(60);
        redis.insert("ephemeral", b"old");

        cache.set_bytes("ephemeral", b"new".to_vec(), Some(0)).await;

        assert_eq!(
            redis.set_call_count(),
            0,
            "zero-TTL set must not issue SETEX"
        );
        assert_eq!(redis.delete_call_count(), 1);
        assert!(!redis.contains_key("ephemeral"));
        assert!(
            cache.availability.unavailable_for(Instant::now()).is_none(),
            "zero-TTL set must not open the fallback circuit"
        );
        assert_eq!(cache.get_bytes("ephemeral").await, None);
        assert_eq!(
            redis.get_call_count(),
            1,
            "circuit stays closed, so the read reaches Redis"
        );
    }

    #[tokio::test]
    async fn zero_ttl_set_if_absent_reports_absence_without_storing() {
        let (cache, redis) = cache_with_fake_redis(60);

        assert!(
            cache
                .set_bytes_if_absent("nonce", b"v".to_vec(), Some(0))
                .await
        );
        assert_eq!(
            redis.set_nx_call_count(),
            0,
            "zero-TTL insert must not issue SET NX EX"
        );
        assert!(!redis.contains_key("nonce"));
        assert_eq!(cache.get_bytes("nonce").await, None);
        assert!(
            cache
                .set_bytes_if_absent("nonce", b"v2".to_vec(), Some(0))
                .await,
            "nothing is retained, so a second zero-TTL insert also succeeds"
        );

        redis.insert("live", b"real");
        assert!(
            !cache
                .set_bytes_if_absent("live", b"v".to_vec(), Some(0))
                .await,
            "an existing live value rejects the insert"
        );
        assert_eq!(cache.get_bytes("live").await, Some(b"real".to_vec()));
    }

    #[tokio::test]
    async fn zero_ttl_set_if_absent_with_open_circuit_uses_local_semantics() {
        let (cache, redis) = cache_with_fake_redis(60);
        open_fallback_circuit(&cache);

        assert!(
            cache
                .set_bytes_if_absent("nonce", b"v".to_vec(), Some(0))
                .await
        );
        assert_eq!(
            redis.get_call_count(),
            0,
            "circuit-open existence check should skip Redis"
        );
        assert_eq!(cache.get_bytes("nonce").await, None);
        assert!(
            cache
                .set_bytes_if_absent("nonce", b"v2".to_vec(), Some(0))
                .await,
            "local zero-TTL entries expire immediately and stay insertable"
        );
    }

    #[tokio::test]
    async fn zero_ttl_set_with_open_circuit_only_clears_local_shadow() {
        let (cache, redis) = cache_with_fake_redis(60);
        open_fallback_circuit(&cache);
        cache.set_bytes("shadow", b"local".to_vec(), Some(60)).await;

        cache.set_bytes("shadow", b"gone".to_vec(), Some(0)).await;

        assert_eq!(
            redis.delete_call_count(),
            0,
            "circuit-open zero-TTL set should skip the Redis delete"
        );
        assert_eq!(cache.local.get_bytes("shadow").await, None);
        assert_eq!(cache.get_bytes("shadow").await, None);
    }

    #[tokio::test]
    async fn zero_default_ttl_treats_missing_ttl_as_immediate_expiry() {
        let (cache, redis) = cache_with_fake_redis(0);

        cache.set_bytes("key", b"value".to_vec(), None).await;

        assert_eq!(redis.set_call_count(), 0);
        assert_eq!(redis.delete_call_count(), 1);
        assert_eq!(cache.get_bytes("key").await, None);
    }

    #[tokio::test]
    async fn command_error_falls_back_for_single_operation_without_opening_circuit() {
        let (cache, redis) = cache_with_fake_redis(60);
        redis.set_fail_command_errors(true);

        cache
            .set_bytes("session", b"fallback".to_vec(), Some(60))
            .await;

        assert_eq!(redis.set_call_count(), 1);
        assert_eq!(
            cache.local.get_bytes("session").await,
            Some(b"fallback".to_vec()),
            "the failed operation still falls back locally"
        );
        assert!(
            cache.availability.unavailable_for(Instant::now()).is_none(),
            "command errors must not open the fallback circuit"
        );

        redis.set_fail_command_errors(false);
        redis.insert("session", b"redis-value");
        assert_eq!(
            cache.get_bytes("session").await,
            Some(b"redis-value".to_vec()),
            "later operations keep reaching Redis"
        );
    }

    #[tokio::test]
    async fn transient_server_error_opens_fallback_circuit() {
        let (cache, redis) = cache_with_fake_redis(60);
        redis.set_fail_operations(true);

        cache
            .set_bytes("session", b"value".to_vec(), Some(60))
            .await;

        assert!(
            cache.availability.unavailable_for(Instant::now()).is_some(),
            "I/O errors still open the fallback circuit"
        );
    }

    #[test]
    fn redis_error_indicates_unavailability_classifies_error_kinds() {
        use redis::{ErrorKind, ServerErrorKind};

        fn error(kind: ErrorKind) -> redis::RedisError {
            redis::RedisError::from((kind, "fake error"))
        }

        for kind in [
            ErrorKind::Io,
            ErrorKind::ClusterConnectionNotFound,
            ErrorKind::Server(ServerErrorKind::BusyLoading),
            ErrorKind::Server(ServerErrorKind::TryAgain),
            ErrorKind::Server(ServerErrorKind::ClusterDown),
            ErrorKind::Server(ServerErrorKind::MasterDown),
            ErrorKind::Server(ServerErrorKind::ReadOnly),
        ] {
            assert!(
                super::redis_error_indicates_unavailability(&error(kind)),
                "{kind:?} should indicate unavailability"
            );
        }

        for kind in [
            ErrorKind::Server(ServerErrorKind::ResponseError),
            ErrorKind::Server(ServerErrorKind::ExecAbort),
            ErrorKind::Server(ServerErrorKind::NoScript),
            ErrorKind::Server(ServerErrorKind::Moved),
            ErrorKind::Server(ServerErrorKind::Ask),
            ErrorKind::Server(ServerErrorKind::CrossSlot),
            ErrorKind::Server(ServerErrorKind::NotBusy),
            ErrorKind::Server(ServerErrorKind::NoSub),
            ErrorKind::Server(ServerErrorKind::NoPerm),
            ErrorKind::AuthenticationFailed,
            ErrorKind::InvalidClientConfig,
            ErrorKind::UnexpectedReturnType,
            ErrorKind::Client,
            ErrorKind::Extension,
            ErrorKind::RESP3NotSupported,
            ErrorKind::Parse,
        ] {
            assert!(
                !super::redis_error_indicates_unavailability(&error(kind)),
                "{kind:?} should not indicate unavailability"
            );
        }
    }

    // ----- GCRA -----

    const GCRA_T0: u64 = 1_800_000_000_000_000;

    fn gcra_limit(period: Duration, burst: u32) -> crate::GcraLimit {
        crate::GcraLimit::new(period, std::num::NonZeroU32::new(burst).unwrap()).unwrap()
    }

    fn manual_clock(micros: u64) -> aster_forge_utils::time::ManualClock {
        crate::gcra::tests::manual_clock(micros)
    }

    fn cache_with_recorder() -> (
        RedisCacheInner<Arc<FakeRedisClient>>,
        Arc<FakeRedisClient>,
        Arc<crate::gcra::tests::CountingRecorder>,
    ) {
        let redis = Arc::new(FakeRedisClient::default());
        redis.server_now.store(GCRA_T0, Ordering::SeqCst);
        let recorder = Arc::new(crate::gcra::tests::CountingRecorder::default());
        (
            RedisCacheInner::new(
                redis.clone(),
                60,
                crate::CacheMetrics::new(recorder.clone()),
            ),
            redis,
            recorder,
        )
    }

    fn other_events(recorder: &crate::gcra::tests::CountingRecorder) -> Vec<crate::CacheEvent> {
        std::mem::take(&mut *recorder.others.lock().unwrap())
    }

    /// An outage opens the circuit once however many operations fail, and its recovery closes
    /// it once; a failed probe after the cooldown is still the same outage.
    #[tokio::test]
    async fn an_outage_reports_one_opening_and_one_closing() {
        use crate::{CacheEvent, RedisCircuitReason};
        let (cache, redis, recorder) = cache_with_recorder();
        redis.set_fail_operations(true);
        for _ in 0..3 {
            assert_eq!(cache.get_bytes("key").await, None);
        }
        cache.set_bytes("key", b"v".to_vec(), Some(60)).await;
        assert_eq!(
            other_events(&recorder),
            [CacheEvent::RedisCircuitOpened {
                reason: RedisCircuitReason::Unavailable
            }]
        );
        // The cooldown expires and the probe fails again: no new opening.
        expire_cooldown(&cache);
        assert_eq!(cache.get_bytes("key").await, Some(b"v".to_vec()));
        assert_eq!(other_events(&recorder), []);
        // Redis is back: the next probe closes the circuit, once.
        redis.set_fail_operations(false);
        expire_cooldown(&cache);
        cache.set_bytes("key", b"w".to_vec(), Some(60)).await;
        cache.set_bytes("key", b"x".to_vec(), Some(60)).await;
        assert_eq!(other_events(&recorder), [CacheEvent::RedisCircuitClosed]);
    }

    /// Review regression (#205): after the cooldown expired, a successful probe used to find the
    /// circuit already cleared, so recovery was neither logged nor counted.
    #[tokio::test]
    async fn recovery_after_the_cooldown_is_reported() {
        let (cache, redis, recorder) = cache_with_recorder();
        redis.set_fail_operations(true);
        let _ = cache.get_bytes("key").await;
        let _ = other_events(&recorder);
        redis.set_fail_operations(false);
        expire_cooldown(&cache);
        let logs = aster_forge_test::logs::CapturedLogs::default();
        logs.capture_future(cache.get_bytes("key")).await;
        assert_eq!(
            other_events(&recorder),
            [crate::CacheEvent::RedisCircuitClosed]
        );
        assert!(
            logs.text().contains("redis cache recovered"),
            "{}",
            logs.text()
        );
    }

    /// Review regression (local round 1): a success admitted before the circuit opened is
    /// stale. It answers its caller but neither closes the circuit nor reports recovery, so the
    /// cooldown holds; a probe admitted after the opening still closes it.
    #[test]
    fn a_stale_success_cannot_close_a_newer_opening() {
        let availability = RedisAvailability::default();
        let now = Instant::now();
        let before = availability.admit(now).unwrap();
        assert!(availability.mark_failure(now, Duration::from_secs(5)));
        assert!(
            !availability.mark_success(before),
            "stale: sent before the outage"
        );
        assert_eq!(
            availability.unavailable_for(now),
            Some(Duration::from_secs(5)),
            "the cooldown holds"
        );
        // A probe after the cooldown, then a reopening while it is in flight: stale too.
        let probe = availability.admit(now + Duration::from_secs(6)).unwrap();
        assert!(!availability.mark_failure(now + Duration::from_secs(6), Duration::from_secs(5)));
        assert!(!availability.mark_success(probe));
        assert!(
            availability
                .unavailable_for(now + Duration::from_secs(7))
                .is_some()
        );
        // The next probe is current and closes it, once.
        let current = availability.admit(now + Duration::from_secs(12)).unwrap();
        assert!(availability.mark_success(current));
        assert!(!availability.mark_success(current));
        assert!(
            availability
                .unavailable_for(now + Duration::from_secs(12))
                .is_none()
        );
    }

    /// A timeout opens the circuit with its own reason.
    #[tokio::test]
    async fn a_timeout_opens_the_circuit_with_its_reason() {
        use crate::{CacheEvent, RedisCircuitReason};
        let (cache, redis, recorder) = cache_with_recorder();
        redis.hang_pings.store(true, Ordering::SeqCst);
        assert!(matches!(
            cache.health_check().await,
            Err(crate::CacheError::RedisHealthCheckTimeout { .. })
        ));
        assert_eq!(
            other_events(&recorder),
            [CacheEvent::RedisCircuitOpened {
                reason: RedisCircuitReason::Timeout
            }]
        );
    }

    /// Every command error is counted with its operation, and the circuit stays closed.
    #[tokio::test]
    async fn command_errors_are_counted_per_operation_and_leave_the_circuit_closed() {
        use crate::CacheEvent;
        let (cache, redis, recorder) = cache_with_recorder();
        redis.set_fail_command_errors(true);
        let _ = cache.get_bytes("key").await;
        let _ = cache.get_bytes("key").await;
        cache.set_bytes("key", b"v".to_vec(), Some(60)).await;
        assert_eq!(
            other_events(&recorder),
            [
                CacheEvent::RedisCommandFailed { operation: "get" },
                CacheEvent::RedisCommandFailed { operation: "get" },
                CacheEvent::RedisCommandFailed { operation: "set" },
            ]
        );
        assert!(
            cache.redis_unavailable_for().is_none(),
            "the circuit stays closed"
        );
    }

    /// Moves the open circuit's deadline into the past, as if the cooldown had elapsed.
    fn expire_cooldown<R: RedisClient>(cache: &RedisCacheInner<R>) {
        let past = Instant::now()
            .checked_sub(REDIS_CACHE_FALLBACK_COOLDOWN * 2)
            .expect("the monotonic clock is past one cooldown");
        let _ = cache
            .availability
            .mark_failure(past, REDIS_CACHE_FALLBACK_COOLDOWN);
    }

    fn events(recorder: &crate::gcra::tests::CountingRecorder) -> Vec<crate::GcraEvent> {
        std::mem::take(&mut *recorder.events.lock().unwrap())
    }

    #[tokio::test]
    async fn gcra_decides_in_redis_with_the_server_clock_while_it_answers() {
        let (cache, redis, recorder) = cache_with_recorder();
        let limit = gcra_limit(Duration::from_secs(1), 2);
        // The caller's clock is ignored on the Redis path: it is far off on purpose.
        let clock = manual_clock(0);
        for remaining in [1, 0] {
            let outcome = cache
                .gcra_acquire(
                    &crate::GcraReady::for_tests(),
                    "bucket",
                    limit,
                    &clock,
                    crate::GcraFallback::Refuse,
                )
                .await
                .unwrap();
            assert_eq!(
                outcome.decision(),
                crate::GcraDecision::Allowed { remaining }
            );
            assert_eq!(outcome.source(), crate::GcraSource::Backend);
        }
        assert_eq!(
            cache
                .gcra_acquire(
                    &crate::GcraReady::for_tests(),
                    "bucket",
                    limit,
                    &clock,
                    crate::GcraFallback::Refuse
                )
                .await
                .unwrap()
                .decision(),
            crate::GcraDecision::Limited {
                retry_after: Duration::from_secs(1)
            }
        );
        assert_eq!(redis.gcra_call_count(), 3);
        assert_eq!(events(&recorder), []);
    }

    /// Redis unreachable, `Local`: the local bucket decides with the caller's clock, every
    /// outcome says so, and every fallback warns (never with the key) and is counted.
    #[tokio::test]
    async fn gcra_local_fallback_decides_locally_reports_and_counts_while_redis_is_unreachable() {
        let (cache, redis, recorder) = cache_with_recorder();
        redis.set_fail_operations(true);
        let limit = gcra_limit(Duration::from_secs(1), 2);
        let clock = manual_clock(GCRA_T0);
        let logs = aster_forge_test::logs::CapturedLogs::default();
        let outcomes = logs
            .capture_future(async {
                let mut outcomes = Vec::new();
                for offset in [0, 0, 0, 999_999, 1_000_000] {
                    clock.set(crate::gcra::tests::at_micros(GCRA_T0 + offset));
                    outcomes.push(
                        cache
                            .gcra_acquire(
                                &crate::GcraReady::for_tests(),
                                "acct:7f3a9c",
                                limit,
                                &clock,
                                crate::GcraFallback::Local,
                            )
                            .await
                            .unwrap(),
                    );
                }
                outcomes
            })
            .await;
        assert_eq!(
            outcomes
                .iter()
                .map(crate::GcraOutcome::decision)
                .collect::<Vec<_>>(),
            [
                crate::GcraDecision::Allowed { remaining: 1 },
                crate::GcraDecision::Allowed { remaining: 0 },
                crate::GcraDecision::Limited {
                    retry_after: Duration::from_secs(1)
                },
                crate::GcraDecision::Limited {
                    retry_after: Duration::from_micros(1)
                },
                crate::GcraDecision::Allowed { remaining: 0 },
            ]
        );
        assert!(
            outcomes
                .iter()
                .all(|outcome| outcome.source() == crate::GcraSource::LocalFallback)
        );
        assert!(
            cache.redis_unavailable_for().is_some(),
            "the circuit opened"
        );
        assert_eq!(redis.gcra_call_count(), 1, "the open circuit skips Redis");
        let text = logs.text();
        assert_eq!(
            text.lines()
                .filter(|line| line.contains("WARN") && line.contains("local bucket"))
                .count(),
            5,
            "{text}"
        );
        assert!(!text.contains("7f3a9c"), "keys are never logged: {text}");
        let seen = events(&recorder);
        assert_eq!(
            seen.iter()
                .filter(|event| **event == crate::GcraEvent::RedisUnavailable)
                .count(),
            5
        );
        assert_eq!(
            seen.iter()
                .filter(|event| **event == crate::GcraEvent::FallbackUsed)
                .count(),
            5
        );
    }

    /// Review regression (round 6): when the local bucket gives no decision (a clock out of
    /// range), the outage is counted but the fallback is not.
    #[tokio::test]
    async fn gcra_local_fallback_without_a_decision_is_not_counted_as_used() {
        let (cache, redis, recorder) = cache_with_recorder();
        redis.set_fail_operations(true);
        let limit = gcra_limit(Duration::from_secs(1), 2);
        let clock = manual_clock(crate::gcra::MAX_GCRA_NOW_MICROS + 1);
        assert_eq!(
            cache
                .gcra_acquire(
                    &crate::GcraReady::for_tests(),
                    "bucket",
                    limit,
                    &clock,
                    crate::GcraFallback::Local
                )
                .await,
            Err(crate::GcraError::ClockOutOfRange)
        );
        assert_eq!(events(&recorder), [crate::GcraEvent::RedisUnavailable]);
        clock.set(crate::gcra::tests::at_micros(GCRA_T0));
        assert!(
            cache
                .gcra_acquire(
                    &crate::GcraReady::for_tests(),
                    "bucket",
                    limit,
                    &clock,
                    crate::GcraFallback::Local
                )
                .await
                .unwrap()
                .is_allowed()
        );
        assert_eq!(
            events(&recorder),
            [
                crate::GcraEvent::RedisUnavailable,
                crate::GcraEvent::FallbackUsed
            ]
        );
    }

    /// Redis unreachable, `Refuse`: `Unavailable`, nothing stored locally, a warning and a
    /// count each time; once Redis is back the bucket was never spent.
    #[tokio::test]
    async fn gcra_refuse_is_unavailable_while_redis_is_unreachable() {
        let (cache, redis, recorder) = cache_with_recorder();
        redis.set_fail_operations(true);
        let limit = gcra_limit(Duration::from_secs(1), 2);
        let clock = manual_clock(GCRA_T0);
        let logs = aster_forge_test::logs::CapturedLogs::default();
        logs.capture_future(async {
            for _ in 0..2 {
                assert_eq!(
                    cache
                        .gcra_acquire(
                            &crate::GcraReady::for_tests(),
                            "bucket",
                            limit,
                            &clock,
                            crate::GcraFallback::Refuse
                        )
                        .await,
                    Err(crate::GcraError::Unavailable)
                );
            }
        })
        .await;
        assert_eq!(
            logs.text()
                .lines()
                .filter(|line| line.contains("WARN") && line.contains("refusing"))
                .count(),
            2
        );
        assert_eq!(events(&recorder), [crate::GcraEvent::RedisUnavailable; 2]);
        // Nothing was put in the local bucket: still in the outage, at the same time, `Local` on
        // the same key finds it full.
        let local = cache
            .gcra_acquire(
                &crate::GcraReady::for_tests(),
                "bucket",
                limit,
                &clock,
                crate::GcraFallback::Local,
            )
            .await
            .unwrap();
        assert_eq!(local.source(), crate::GcraSource::LocalFallback);
        assert_eq!(
            local.decision(),
            crate::GcraDecision::Allowed { remaining: 1 }
        );
        // Once Redis is back, Redis decides; it never saw the refused attempts either.
        redis.set_fail_operations(false);
        cache.availability.mark_success(cache.availability.epoch());
        assert_eq!(
            cache
                .gcra_acquire(
                    &crate::GcraReady::for_tests(),
                    "bucket",
                    limit,
                    &clock,
                    crate::GcraFallback::Refuse
                )
                .await
                .unwrap()
                .decision(),
            crate::GcraDecision::Allowed { remaining: 1 }
        );
    }

    /// A command error is not an outage: `CommandFailed` under both policies, no local bucket,
    /// no open circuit, nothing counted as unavailability.
    #[tokio::test]
    async fn gcra_command_error_is_no_decision_whatever_the_fallback() {
        let (cache, redis, recorder) = cache_with_recorder();
        redis.set_fail_command_errors(true);
        let limit = gcra_limit(Duration::from_secs(1), 1);
        let clock = manual_clock(GCRA_T0);
        for fallback in [crate::GcraFallback::Local, crate::GcraFallback::Refuse] {
            assert_eq!(
                cache
                    .gcra_acquire(
                        &crate::GcraReady::for_tests(),
                        "bucket",
                        limit,
                        &clock,
                        fallback
                    )
                    .await,
                Err(crate::GcraError::CommandFailed),
                "{fallback:?}"
            );
        }
        assert!(cache.redis_unavailable_for().is_none());
        assert_eq!(events(&recorder), []);
        // The local bucket was not touched: an outage now starts it fresh.
        redis.set_fail_command_errors(false);
        redis.set_fail_operations(true);
        assert_eq!(
            cache
                .gcra_acquire(
                    &crate::GcraReady::for_tests(),
                    "bucket",
                    limit,
                    &clock,
                    crate::GcraFallback::Local
                )
                .await
                .unwrap()
                .decision(),
            crate::GcraDecision::Allowed { remaining: 0 }
        );
    }

    /// Review regression (rounds 2 and 4): outage, recovery, outage. The local bucket spent in
    /// the first outage is continued in the second, even after Redis answered for that very
    /// name and the byte API read, wrote and deleted the same name in between.
    #[tokio::test]
    async fn gcra_local_bucket_survives_recovery_and_byte_calls_between_outages() {
        let (cache, redis, _) = cache_with_recorder();
        let limit = gcra_limit(Duration::from_mins(1), 1);
        let clock = manual_clock(GCRA_T0);
        redis.set_fail_operations(true);
        let first = cache
            .gcra_acquire(
                &crate::GcraReady::for_tests(),
                "bucket",
                limit,
                &clock,
                crate::GcraFallback::Local,
            )
            .await
            .unwrap();
        assert!(first.is_allowed());
        assert_eq!(first.source(), crate::GcraSource::LocalFallback);
        // Recovery: Redis answers, for the bucket and for byte calls on the same name.
        redis.set_fail_operations(false);
        cache.availability.mark_success(cache.availability.epoch());
        let shared = cache
            .gcra_acquire(
                &crate::GcraReady::for_tests(),
                "bucket",
                limit,
                &clock,
                crate::GcraFallback::Local,
            )
            .await
            .unwrap();
        assert_eq!(shared.source(), crate::GcraSource::Backend);
        assert_eq!(cache.get_bytes("bucket").await, None);
        cache.set_bytes("bucket", b"x".to_vec(), Some(60)).await;
        cache.delete("bucket").await;
        cache.invalidate_prefix("").await;
        // Second outage: the local bucket is still spent.
        redis.set_fail_operations(true);
        let second = cache
            .gcra_acquire(
                &crate::GcraReady::for_tests(),
                "bucket",
                limit,
                &clock,
                crate::GcraFallback::Local,
            )
            .await
            .unwrap();
        assert_eq!(second.source(), crate::GcraSource::LocalFallback);
        assert_eq!(
            second.decision(),
            crate::GcraDecision::Limited {
                retry_after: Duration::from_mins(1)
            }
        );
    }

    /// A full fallback map refuses new buckets with a distinct decision, counted with the
    /// fallback as its source.
    #[tokio::test]
    async fn gcra_full_fallback_map_refuses_and_counts() {
        let (cache, redis, recorder) = cache_with_recorder();
        let cache = RedisCacheInner {
            local: super::MemoryCache::local_fallback(60, cache.metrics.clone())
                .with_gcra_capacity(std::num::NonZeroUsize::MIN),
            ..cache
        };
        redis.set_fail_operations(true);
        let limit = gcra_limit(Duration::from_mins(1), 1);
        let clock = manual_clock(GCRA_T0);
        assert!(
            cache
                .gcra_acquire(
                    &crate::GcraReady::for_tests(),
                    "a",
                    limit,
                    &clock,
                    crate::GcraFallback::Local
                )
                .await
                .unwrap()
                .is_allowed()
        );
        assert_eq!(
            cache
                .gcra_acquire(
                    &crate::GcraReady::for_tests(),
                    "b",
                    limit,
                    &clock,
                    crate::GcraFallback::Local
                )
                .await
                .unwrap()
                .decision(),
            crate::GcraDecision::Refused {
                reason: crate::GcraRefusal::CapacityExhausted
            }
        );
        assert!(
            events(&recorder).contains(&crate::GcraEvent::CapacityExhausted {
                source: crate::GcraSource::LocalFallback
            })
        );
    }

    #[tokio::test]
    async fn gcra_over_long_keys_are_refused_before_redis() {
        let (cache, redis, _) = cache_with_recorder();
        let limit = gcra_limit(Duration::from_secs(1), 1);
        let clock = manual_clock(GCRA_T0);
        assert!(
            cache
                .gcra_acquire(
                    &crate::GcraReady::for_tests(),
                    &"k".repeat(512),
                    limit,
                    &clock,
                    crate::GcraFallback::Refuse
                )
                .await
                .is_ok()
        );
        assert_eq!(
            cache
                .gcra_acquire(
                    &crate::GcraReady::for_tests(),
                    &"k".repeat(513),
                    limit,
                    &clock,
                    crate::GcraFallback::Refuse
                )
                .await,
            Err(crate::GcraError::InvalidKey { len: 513, max: 512 })
        );
        assert_eq!(redis.gcra_call_count(), 1);
    }

    #[test]
    fn gcra_bucket_keys_cannot_collide_with_byte_keys() {
        let key = super::gcra_redis_key("bucket");
        assert!(key.starts_with(super::GCRA_KEY_PREFIX));
        assert!(std::str::from_utf8(&key).is_err(), "no &str can equal it");
    }

    #[test]
    fn gcra_replies_decode_only_well_formed_values() {
        use super::gcra_decision_from_reply as decode;
        assert_eq!(
            decode(Some((1, 0))),
            Ok(crate::GcraDecision::Allowed { remaining: 0 })
        );
        assert_eq!(
            decode(Some((0, 1))),
            Ok(crate::GcraDecision::Limited {
                retry_after: Duration::from_micros(1)
            })
        );
        assert_eq!(decode(Some((2, 0))), Err(crate::GcraError::ClockOutOfRange));
        for invalid in [
            None,
            Some((1, -1)),
            Some((1, i64::from(u32::MAX) + 1)),
            Some((0, 0)),
            Some((0, -5)),
            Some((3, 1)),
            Some((-1, 1)),
        ] {
            assert_eq!(
                decode(invalid),
                Err(crate::GcraError::CorruptState),
                "{invalid:?}"
            );
        }
    }

    /// An `INFO memory` reply with the given `maxmemory` and `maxmemory_policy` lines (`None`
    /// leaves the line out), between the neighbouring fields a real reply has.
    fn info_memory(maxmemory: Option<&str>, policy: Option<&str>) -> String {
        let maxmemory = maxmemory
            .map(|value| ["maxmemory:", value, "\r\nmaxmemory_human:0B\r\n"].concat())
            .unwrap_or_default();
        let policy = policy
            .map(|value| ["maxmemory_policy:", value, "\r\n"].concat())
            .unwrap_or_default();
        [
            "# Memory\r\nused_memory:1043280\r\nused_memory_human:1018.83K\r\n",
            &maxmemory,
            &policy,
            "allocator_frag_ratio:1.00\r\n",
        ]
        .concat()
    }

    /// `RequireNoEviction` accepts only a Redis that keeps keys until they expire, and refuses an
    /// evicting or unreadable one with the setting it found.
    #[test]
    fn require_no_eviction_accepts_only_a_redis_that_does_not_evict() {
        use crate::RedisEvictionPolicy::RequireNoEviction;
        for (maxmemory, policy) in [
            ("0", "noeviction"),
            ("67108864", "noeviction"),
            ("0", "allkeys-lru"),
            ("0", "volatile-ttl"),
        ] {
            assert_eq!(
                super::check_redis_eviction(
                    &info_memory(Some(maxmemory), Some(policy)),
                    RequireNoEviction
                ),
                Ok(()),
                "{maxmemory} {policy}"
            );
        }
        for policy in [
            "allkeys-lru",
            "volatile-lru",
            "allkeys-lfu",
            "volatile-lfu",
            "allkeys-random",
            "volatile-random",
            "volatile-ttl",
        ] {
            assert_eq!(
                super::check_redis_eviction(
                    &info_memory(Some("1"), Some(policy)),
                    RequireNoEviction
                ),
                Err(crate::GcraStartupError::RedisEvictionUnsafe {
                    maxmemory: 1,
                    policy: policy.to_string()
                })
            );
        }
        let message = super::check_redis_eviction(
            &info_memory(Some("67108864"), Some("allkeys-lru")),
            RequireNoEviction,
        )
        .unwrap_err()
        .to_string();
        for needle in [
            "maxmemory 67108864",
            "maxmemory-policy allkeys-lru",
            "noeviction",
            "redis_eviction = \"accept_eviction_risk\"",
        ] {
            assert!(message.contains(needle), "{needle}: {message}");
        }
        for (info, missing) in [
            (info_memory(None, Some("noeviction")), "maxmemory"),
            (info_memory(Some(""), Some("noeviction")), "maxmemory"),
            (info_memory(Some("-1"), Some("noeviction")), "maxmemory"),
            (info_memory(Some("64mb"), Some("noeviction")), "maxmemory"),
            (info_memory(Some("0"), None), "maxmemory_policy"),
            (info_memory(Some("0"), Some("")), "maxmemory_policy"),
            (String::new(), "maxmemory"),
        ] {
            let refused = super::check_redis_eviction(&info, RequireNoEviction);
            assert_eq!(
                refused,
                Err(crate::GcraStartupError::RedisEvictionUnknown { field: missing }),
                "{info:?}"
            );
            assert!(
                refused
                    .unwrap_err()
                    .to_string()
                    .contains("redis_eviction = \"accept_eviction_risk\""),
            );
        }
    }

    /// `AcceptEvictionRisk` always starts; it warns once with the observed setting when Redis
    /// may evict or the setting cannot be read, and stays quiet when Redis does not evict.
    #[test]
    fn accept_eviction_risk_starts_and_warns_with_the_observed_setting() {
        use crate::RedisEvictionPolicy::AcceptEvictionRisk;
        let warnings = |info: String| {
            let logs = aster_forge_test::logs::CapturedLogs::default();
            logs.capture(|| {
                assert_eq!(
                    super::check_redis_eviction(&info, AcceptEvictionRisk),
                    Ok(())
                );
            });
            logs.text()
                .lines()
                .filter(|line| line.contains("WARN"))
                .map(str::to_string)
                .collect::<Vec<_>>()
        };
        let evicting = warnings(info_memory(Some("67108864"), Some("allkeys-lru")));
        assert_eq!(evicting.len(), 1, "{evicting:?}");
        assert!(evicting[0].contains("allkeys-lru"), "{evicting:?}");
        assert!(evicting[0].contains("67108864"), "{evicting:?}");
        let unreadable = warnings(info_memory(Some("0"), None));
        assert_eq!(unreadable.len(), 1, "{unreadable:?}");
        assert!(unreadable[0].contains("maxmemory_policy"), "{unreadable:?}");
        assert_eq!(
            warnings(info_memory(Some("0"), Some("allkeys-lru"))),
            Vec::<String>::new()
        );
        assert_eq!(
            warnings(info_memory(Some("67108864"), Some("noeviction"))),
            Vec::<String>::new()
        );
    }

    /// The whole startup check on the backend: version first, then eviction; every failure of
    /// an `INFO` is classified (refused vs unavailable vs timed out), and only
    /// `AcceptEvictionRisk` tolerates an unreadable `INFO memory`, with one warning.
    #[tokio::test]
    async fn gcra_startup_checks_classify_every_failure() {
        use crate::GcraStartupError as E;
        use crate::RedisEvictionPolicy::{AcceptEvictionRisk, RequireNoEviction};
        let check = async |scripts: &[(&'static str, FakeInfo)], eviction| {
            let (cache, redis) = cache_with_fake_redis(60);
            for (section, reply) in scripts {
                redis.script_info(section, reply.clone());
            }
            let logs = aster_forge_test::logs::CapturedLogs::default();
            let result = logs
                .capture_future(cache.check_gcra_support(eviction))
                .await;
            let warnings = logs
                .text()
                .lines()
                .filter(|line| line.contains("WARN"))
                .count();
            (result, warnings)
        };
        for eviction in [RequireNoEviction, AcceptEvictionRisk] {
            assert_eq!(check(&[], eviction).await, (Ok(()), 0));
            let old = [(
                "server",
                FakeInfo::Reply("redis_version:4.0.14\r\n".to_string()),
            )];
            assert_eq!(
                check(&old, eviction).await.0,
                Err(E::RedisVersionUnsupported {
                    found: "4.0.14".to_string(),
                    required: "5.0"
                })
            );
            let Err(E::RedisCheckRefused {
                command: "INFO server",
                error,
            }) = check(&[("server", FakeInfo::Denied)], eviction).await.0
            else {
                panic!("a refused INFO server refuses to start");
            };
            assert!(error.contains("no permissions"), "{error}");
            assert!(matches!(
                check(&[("server", FakeInfo::Dropped)], eviction).await.0,
                Err(E::RedisUnavailable {
                    command: "INFO server",
                    ..
                })
            ));
            assert!(matches!(
                check(&[("server", FakeInfo::Hangs)], eviction).await.0,
                Err(E::RedisUnavailable { command: "INFO server", ref error }) if error.contains("timed out")
            ));
        }
        let evicting = [(
            "memory",
            FakeInfo::Reply(info_memory(Some("1"), Some("allkeys-lru"))),
        )];
        assert!(matches!(
            check(&evicting, RequireNoEviction).await.0,
            Err(E::RedisEvictionUnsafe { .. })
        ));
        assert_eq!(check(&evicting, AcceptEvictionRisk).await, (Ok(()), 1));
        for failure in [FakeInfo::Denied, FakeInfo::Dropped, FakeInfo::Hangs] {
            let scripts = [("memory", failure)];
            assert!(matches!(
                check(&scripts, RequireNoEviction).await.0,
                Err(E::RedisCheckRefused {
                    command: "INFO memory",
                    ..
                } | E::RedisUnavailable {
                    command: "INFO memory",
                    ..
                })
            ));
            assert_eq!(check(&scripts, AcceptEvictionRisk).await, (Ok(()), 1));
        }
    }

    /// Both sides of the Redis 5.0 boundary, read from `INFO server`.
    #[test]
    fn the_redis_version_is_checked_at_both_sides_of_five() {
        let info = |version: &str| {
            format!("# Server\r\nredis_version:{version}\r\nredis_mode:standalone\r\n")
        };
        for supported in ["5.0.0", "5.0.14", "6.2.6", "7.2.4", "10.0.0"] {
            assert_eq!(
                super::check_redis_version(&info(supported)),
                Ok(()),
                "{supported}"
            );
        }
        for old in ["4.0.14", "4.9.9", "3.2.0"] {
            assert_eq!(
                super::check_redis_version(&info(old)),
                Err(crate::GcraStartupError::RedisVersionUnsupported {
                    found: old.to_string(),
                    required: "5.0"
                }),
                "{old}"
            );
        }
        for unknown in [
            "# Server\r\nredis_mode:standalone\r\n".to_string(),
            info(""),
            info("seven"),
            info("7"),
        ] {
            assert_eq!(
                super::check_redis_version(&unknown),
                Err(crate::GcraStartupError::RedisVersionUnknown { required: "5.0" })
            );
        }
        let message = super::check_redis_version(&info("4.0.14"))
            .unwrap_err()
            .to_string();
        assert!(
            message.contains("require Redis 5.0") && message.contains("4.0.14"),
            "{message}"
        );
    }

    /// The production arithmetic text run in a real Redis, with its time source swapped for a
    /// fixed `now`, matches `gcra::step` exactly across boundaries: the Lua and the Rust
    /// implementation are one algorithm. (The server-clock source itself is exercised by the
    /// container tests.)
    #[tokio::test]
    async fn the_lua_arithmetic_matches_gcra_step_exactly() {
        const GCRA_TIME_FROM_ARGV: &str = "\nlocal now = tonumber(ARGV[3])\n";
        static SUITE: std::sync::OnceLock<aster_forge_test::suite::TestContainerSuite> =
            std::sync::OnceLock::new();
        let suite = SUITE
            .get_or_init(|| aster_forge_test::suite::TestContainerSuite::new("asterforge-cache"));
        let container = aster_forge_test::redis::RedisTestContainer::start(suite).await;
        let client = redis::Client::open(container.url()).unwrap();
        let mut conn = client.get_multiplexed_async_connection().await.unwrap();
        let script = redis::Script::new(&format!("{GCRA_TIME_FROM_ARGV}{}", super::GCRA_BODY));
        // The same body, plus what it wrote, read in the same execution. A local `redis` shadows
        // the global one so the body's `PEXPIREAT` is recorded rather than applied: the fixed
        // `now` here is not Redis's real time, and an absolute deadline in the past would delete
        // the key before it could be compared.
        let observed = redis::Script::new(&format!(
            "local server = redis\n\
             local expire_at = -1\n\
             local redis = setmetatable({{call = function(command, ...)\n\
                 if command == 'PEXPIREAT' then expire_at = tonumber(select(2, ...)) return 1 end\n\
                 return server.call(command, ...)\n\
             end}}, {{__index = server}})\n\
             {GCRA_TIME_FROM_ARGV}local reply = (function(){}end)()\n\
             local after = server.call('GET', KEYS[1]) or ''\n\
             if not reply then return {{-1, 0, after, expire_at}} end\n\
             return {{reply[1], reply[2], after, expire_at}}",
            super::GCRA_BODY
        ));
        let run = format!("lua-diff:{}", std::process::id());

        let periods = [1_u64, 7, 1_000, 1_000_000, 86_400_000_000];
        let bursts = [1_u32, 2, 5, 47];
        let nows = [
            0_u64,
            1,
            GCRA_T0,
            crate::gcra::MAX_GCRA_NOW_MICROS - 1,
            crate::gcra::MAX_GCRA_NOW_MICROS,
        ];
        let mut cases = 0;
        for period in periods {
            for burst in bursts {
                let limit = gcra_limit(Duration::from_micros(period), burst);
                let span = period * u64::from(burst);
                for now in nows {
                    let mut stored = vec![None, Some(0), Some(now)];
                    for offset in [1, period - 1, period, period + 1, span - 1, span, span + 1] {
                        stored.push(now.checked_sub(offset));
                        stored.push(now.checked_add(offset));
                    }
                    stored.push(Some(crate::gcra::MAX_GCRA_TAT_MICROS));
                    for stored in stored {
                        check_lua_case(
                            &observed,
                            &mut conn,
                            &format!("{run}:{cases}"),
                            limit,
                            now,
                            stored,
                        )
                        .await;
                        cases += 1;
                    }
                }
            }
        }
        // Review regression (round 5): the widest span at the top of the range, twice on one
        // bucket. The second attempt is limited, not "corrupt".
        let widest =
            crate::GcraLimit::new(crate::MAX_GCRA_SPAN, std::num::NonZeroU32::MIN).unwrap();
        let top = crate::gcra::MAX_GCRA_NOW_MICROS;
        let first = crate::gcra::step(None, top, widest).unwrap().new_tat;
        for stored in [None, first] {
            check_lua_case(
                &observed,
                &mut conn,
                &format!("{run}:top-{stored:?}"),
                widest,
                top,
                stored,
            )
            .await;
        }
        // A clock out of range.
        let key = format!("{run}:late");
        let reply: Option<(i64, i64)> = script
            .key(&key)
            .arg(1_000)
            .arg(1)
            .arg(crate::gcra::MAX_GCRA_NOW_MICROS + 1)
            .invoke_async(&mut conn)
            .await
            .unwrap();
        assert_eq!(reply, Some((2, 0)));
        let before_epoch: Option<(i64, i64)> = script
            .key(&key)
            .arg(1_000)
            .arg(1)
            .arg(-1)
            .invoke_async(&mut conn)
            .await
            .unwrap();
        assert_eq!(before_epoch, Some((2, 0)));
        // 5 periods × 4 bursts × 5 times × 18 stored values.
        assert_eq!(cases, 1_800);
    }

    /// One case of [`the_lua_arithmetic_matches_gcra_step_exactly`]: plant `stored`, run the
    /// script at `now`, and compare its reply and the value it left (read inside the same
    /// execution) with `gcra::step`.
    async fn check_lua_case(
        script: &redis::Script,
        conn: &mut redis::aio::MultiplexedConnection,
        key: &str,
        limit: crate::GcraLimit,
        now: u64,
        stored: Option<u64>,
    ) {
        if let Some(tat) = stored {
            redis::cmd("SET")
                .arg(key)
                .arg(tat.to_string())
                .query_async::<()>(conn)
                .await
                .unwrap();
        }
        let (kind, value, after, expire_at): (i64, i64, String, i64) = script
            .key(key)
            .arg(limit.period_micros())
            .arg(limit.burst().get())
            .arg(now)
            .invoke_async(conn)
            .await
            .unwrap();
        let reply = (kind != -1).then_some((kind, value));
        let after = (!after.is_empty()).then_some(after);
        let context = format!("{limit:?}, now {now}, stored {stored:?}");
        match crate::gcra::step(stored, now, limit) {
            None => {
                assert_eq!(reply, None, "{context}");
                assert_eq!(after, stored.map(|tat| tat.to_string()), "{context}");
                assert_eq!(expire_at, -1, "{context}: nothing written, no expiry set");
            }
            Some(crate::gcra::GcraStep {
                decision: crate::GcraDecision::Allowed { remaining },
                new_tat: Some(new_tat),
            }) => {
                assert_eq!(reply, Some((1, i64::from(remaining))), "{context}");
                assert_eq!(after, Some(new_tat.to_string()), "{context}");
                // Review regression (remote round 1): an absolute deadline, from the TAT alone.
                assert_eq!(
                    expire_at,
                    i64::try_from(new_tat.div_ceil(1_000) + 1).unwrap(),
                    "{context}"
                );
            }
            Some(crate::gcra::GcraStep {
                decision: crate::GcraDecision::Limited { retry_after },
                new_tat: None,
            }) => {
                assert_eq!(
                    reply,
                    Some((0, i64::try_from(retry_after.as_micros()).unwrap())),
                    "{context}"
                );
                assert_eq!(after, stored.map(|tat| tat.to_string()), "{context}");
                assert_eq!(expire_at, -1, "{context}: nothing written, no expiry set");
            }
            Some(other) => panic!("inconsistent step {other:?}"),
        }
        redis::cmd("DEL")
            .arg(key)
            .query_async::<()>(conn)
            .await
            .unwrap();
    }

    /// The TLS backend is the product's choice on `aster_forge_redis`; without one, a `rediss://`
    /// cache fails at construction, before any connection, with the shared error.
    #[tokio::test]
    async fn a_tls_endpoint_needs_the_products_redis_tls_backend() {
        let endpoint = "rediss://cache.example:6380";
        let missing = match aster_forge_redis::client(&aster_forge_redis::RedisEndpoint::Url(
            endpoint.into(),
        )) {
            // With a backend this would try to connect; aster_forge_redis covers that case.
            Ok(_) => return,
            Err(aster_forge_redis::RedisClientError::Tls(missing)) => missing,
            Err(other) => panic!("{other:?}"),
        };
        let Err(error) =
            super::RedisCache::new(endpoint, 60, crate::CacheMetrics::disabled()).await
        else {
            panic!("rediss:// without a TLS backend must be refused");
        };
        assert!(
            matches!(
                &error,
                crate::CacheError::RedisClient(aster_forge_redis::RedisClientError::Tls(found))
                    if *found == missing
            ),
            "{error:?}"
        );
    }
}
