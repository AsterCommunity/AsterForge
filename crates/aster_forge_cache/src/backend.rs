//! The cache backend: the object-safe [`CacheBackend`] trait with its JSON extension
//! [`CacheExt`], the counter encoding and [`CacheScope`] it reports, the two implementations
//! (`memory`, `redis`) with the reservation set they share, and [`create_cache`], the one
//! constructor.

// `cache_backend_forward!` is test support: it writes a `CacheBackend` test double's forwarding
// bodies and is compiled only with the `test-support` feature (or the crate's own unit tests).
// Production wrappers forward every method by hand: the trait deliberately has no default
// implementations so a wrapper cannot silently skip forwarding.
#[cfg(any(test, feature = "test-support"))]
mod forward;
#[cfg(feature = "memory")]
pub(super) mod memory;
#[cfg(feature = "redis")]
pub(super) mod redis;
#[cfg(feature = "memory")]
pub(super) mod reservation;

use async_trait::async_trait;
use serde::{Serialize, de::DeserializeOwned};
#[cfg(feature = "memory")]
use std::sync::Arc;

#[cfg(feature = "redis")]
use crate::redis_endpoint_host;
#[cfg(feature = "memory")]
use crate::{CacheBackendFailurePolicy, CacheConfig, CacheConfigProblem, CacheError, CacheMetrics};
use crate::{
    CacheGroup, GcraError, GcraFallback, GcraLimit, GcraOutcome, GcraReady, GcraStartupError,
    GroupFill, GroupLookup, RedisEvictionPolicy, Result,
};
// Only the docs name the limiter's items here.
#[cfg(doc)]
use crate::{DEFAULT_GCRA_BUCKET_CAPACITY, GcraDecision, GcraEvent, GcraLimiter, GcraRefusal};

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
/// backend it was given, never the configuration's backend name. A Redis cache stays
/// [`Shared`](Self::Shared) while it serves from its local fallback, including when Redis was
/// unreachable at startup ([`CacheBackendFailurePolicy::FallbackToMemory`]).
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
    /// Writes a raw byte value only when the key is absent, claiming it for this caller:
    /// [`SetIfAbsent::Claimed`] when this call wrote it, else [`SetIfAbsent::NotClaimed`] (a live
    /// value, an insert in flight, or a full local reservation set; see the enum).
    ///
    /// With a TTL of `0` the value expires immediately: the call reports whether a live value
    /// existed, and a `Claimed` keeps nothing.
    async fn set_bytes_if_absent(
        &self,
        key: &str,
        value: Vec<u8>,
        ttl_secs: Option<u64>,
    ) -> SetIfAbsent;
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
    ///   `delete`, `take_bytes` or group call can read, write or reset one, on any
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
        clock: &dyn aster_forge_utils::time::TimeSource,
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
    /// Reads the entry `leaf` of `group`, returning the cached value, if any, and the
    /// [`GroupFill`] that stores a fresh one.
    ///
    /// Group entries are a namespace of their own: no byte-API key names one. An entry is
    /// visible only while no invalidation of its group, or of a group that contains it, and no
    /// [`delete_in_group`](Self::delete_in_group) of it happened since it was filled. A lookup
    /// that starts after [`invalidate_group`](Self::invalidate_group) returns never sees a value
    /// filled before it.
    ///
    /// A miss leaves a marker for the entry (a cheap write, lasting about a minute) that the fill
    /// checks; concurrent misses share it, so the first of their fills lands. Wrappers must
    /// forward the call; there is deliberately no default implementation.
    async fn lookup_in_group(&self, group: &CacheGroup, leaf: &str) -> GroupLookup;
    /// Stores `value` for the entry `fill` came from, with the TTL of
    /// [`set_bytes`](Self::set_bytes) (`None` the default, `Some(0)` removes the entry). Returns
    /// whether it was stored ([`FillOutcome`]).
    ///
    /// It is a compare-and-set: it stores nothing when, since the lookup, the entry's groups were
    /// invalidated, the entry was deleted or filled by another fill, or about a minute passed
    /// (the miss marker expired). So load the value *after* the lookup: a change committed
    /// before the load is in the value, and a change committed after it is followed by its
    /// invalidation, which voids the fill. A fill issued by another kind of backend, or by another memory store,
    /// stores nothing; a Redis fill may be used by any instance on the same Redis.
    async fn fill_in_group(
        &self,
        fill: GroupFill,
        value: Vec<u8>,
        ttl_secs: Option<u64>,
    ) -> FillOutcome;
    /// Removes the entries `leaves` of `group`, and voids the fills of lookups that read them.
    async fn delete_in_group(&self, group: &CacheGroup, leaves: &[&str]);
    /// Removes the entry `leaf` of `group`, and voids the fills of lookups that read it: the
    /// one-leaf form of [`delete_in_group`](Self::delete_in_group), so a caller does not build a
    /// one-element slice. Backends with a direct single-leaf delete may override it; the default
    /// calls `delete_in_group` with that one leaf.
    async fn delete_one_in_group(&self, group: &CacheGroup, leaf: &str) {
        self.delete_in_group(group, &[leaf]).await;
    }
    /// Invalidates every entry of `group` and of every group under it, at a cost independent of
    /// how many there are: the group's generation is dropped, so lookups no longer match the
    /// entries tagged with it, and fills of earlier lookups store nothing. The entries are not
    /// touched; they expire by their own TTL.
    async fn invalidate_group(&self, group: &CacheGroup);
}

/// Whether a read found a value: only for the TRACE line of a lookup.
#[cfg(feature = "memory")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Lookup {
    Hit,
    Miss,
}

#[cfg(feature = "memory")]
impl Lookup {
    pub(crate) const fn of<T: ?Sized>(value: Option<&T>) -> Self {
        match value {
            Some(_) => Self::Hit,
            None => Self::Miss,
        }
    }
}

/// Whether [`CacheBackend::set_bytes_if_absent`] claimed the key for this caller. It fails
/// closed: whenever this call cannot tell that it is the first writer, the answer is
/// `NotClaimed`, so a nonce, a replay guard or a slot claim never acts twice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use = "only a `Claimed` caller may act as the key's first writer"]
pub enum SetIfAbsent {
    /// The key was absent and this call wrote the value. With a TTL of `0` the value expires at
    /// once, so the claim keeps nothing.
    Claimed,
    /// This call did not claim the key, and wrote nothing: a live value is there, another insert
    /// of the key is in flight, or the local reservation set (the memory backend and the Redis
    /// backend's local fallback) is full.
    NotClaimed,
}

/// What a group fill ([`CacheBackend::fill_in_group`], [`CacheExt::fill`]) did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use = "a fill may store nothing; a caller that needs the value cached checks"]
pub enum FillOutcome {
    /// The value is stored for the entry the lookup came from.
    Stored,
    /// Nothing was stored: the fill was voided (an invalidation, a delete, another fill, an
    /// expired miss marker, a fill from another store), the backend failed, or the value did not
    /// serialize.
    NotStored,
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

    /// Reads and deserializes the entry `leaf` of `group`
    /// ([`CacheBackend::lookup_in_group`]). A value that does not deserialize is a miss; its
    /// fill replaces it.
    fn lookup<T: DeserializeOwned + Send>(
        &self,
        group: &CacheGroup,
        leaf: &str,
    ) -> impl std::future::Future<Output = GroupLookup<T>> + Send;

    /// Serializes and stores a value with a fill from [`lookup`](Self::lookup)
    /// ([`CacheBackend::fill_in_group`]); [`FillOutcome::NotStored`] also when the value does not
    /// serialize.
    fn fill<T: Serialize + Send + Sync>(
        &self,
        fill: GroupFill,
        value: &T,
        ttl_secs: Option<u64>,
    ) -> impl std::future::Future<Output = FillOutcome> + Send;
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

    async fn lookup<T: DeserializeOwned + Send>(
        &self,
        group: &CacheGroup,
        leaf: &str,
    ) -> GroupLookup<T> {
        let GroupLookup { value, fill } = self.lookup_in_group(group, leaf).await;
        GroupLookup {
            value: value.and_then(|bytes| serde_json::from_slice(&bytes).ok()),
            fill,
        }
    }

    async fn fill<T: Serialize + Send + Sync>(
        &self,
        fill: GroupFill,
        value: &T,
        ttl_secs: Option<u64>,
    ) -> FillOutcome {
        match serde_json::to_vec(value) {
            Ok(bytes) => self.fill_in_group(fill, bytes, ttl_secs).await,
            Err(_) => FillOutcome::NotStored,
        }
    }
}

/// Creates the configured cache backend, the one cache constructor; `failure_policy` decides
/// what a Redis that does not answer at startup does.
///
/// # Errors
///
/// A configuration error ([`CacheError::is_unavailable`] is false: an unknown or uncompiled
/// backend, an invalid Redis URL or endpoint, a `rediss://` endpoint without a Redis TLS backend,
/// a TLS handshake the client refuses (an untrusted or mismatched certificate, a plaintext
/// server behind `rediss://`), or a Redis that refuses the connection deterministically, such as
/// failed authentication)
/// returns [`CacheError`] whatever the policy: it would fail the same way on every start (#388).
/// An unavailable Redis (unreachable, or in a transient state) returns it under
/// [`CacheBackendFailurePolicy::ReturnError`]; under
/// [`CacheBackendFailurePolicy::FallbackToMemory`] the Redis cache starts on its local fallback
/// and reconnects by itself when Redis answers.
#[cfg(feature = "memory")]
pub async fn create_cache(
    config: &CacheConfig,
    #[cfg_attr(
        not(feature = "redis"),
        expect(unused_variables, reason = "only a Redis cache can fail to connect")
    )]
    failure_policy: CacheBackendFailurePolicy,
    metrics: CacheMetrics,
) -> Result<Arc<dyn CacheBackend>> {
    match config.normalized_backend().as_ref() {
        #[cfg(feature = "redis")]
        "redis" => {
            let cache = self::redis::RedisCache::open(
                &config.endpoint,
                config.default_ttl,
                metrics,
                failure_policy,
            )
            .await?;
            aster_forge_logging::info!(
                backend = "redis",
                endpoint_host = redis_endpoint_host(&config.endpoint).as_deref(),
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
            Ok(create_memory_cache(config.default_ttl, metrics))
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

#[cfg(feature = "memory")]
fn create_memory_cache(default_ttl: u64, metrics: CacheMetrics) -> Arc<dyn CacheBackend> {
    Arc::new(memory::MemoryCache::new(default_ttl, metrics))
}
