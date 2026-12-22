//! In-memory cache backend implementation.
//!
//! The backend is intended for local development, tests, and fallback paths where durability is not
//! required. It layers explicit per-entry expiration and a reservation set over `moka` so common
//! cache operations keep the same semantics as the Redis backend.

mod groups;

use crate::backend::Lookup;
use crate::{
    CacheBackend, CacheGroup, CacheMetrics, DEFAULT_GCRA_BUCKET_CAPACITY, FillOutcome, GcraError,
    GcraFallback, GcraLimit, GcraOutcome, GcraSource, GroupFill, GroupLookup, MAX_COUNTER_VALUE,
    Result, SetIfAbsent,
    backend::reservation::{ReservationGuard, ReservationSet},
    parse_counter,
    rate::gcra::GcraStore,
};
use aster_forge_utils::time::TimeSource;
use async_trait::async_trait;
use moka::future::Cache;
use moka::ops::compute::{CompResult, Op};
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::{Duration, Instant};

const MEMORY_CACHE_MAX_BYTES: u64 = 64 * 1024 * 1024;

/// In-process cache backend backed by `moka`.
///
/// GCRA buckets live in their own map beside the byte cache (moka may evict or decline entries,
/// which for a bucket would hand out a fresh budget), so no byte-API call can reach them. Cache
/// groups live in their own store too.
pub struct MemoryCache {
    cache: Cache<String, MemoryCacheValue>,
    default_ttl: u64,
    reservations: ReservationSet,
    groups: groups::GroupStore,
    gcra: GcraStore,
    gcra_role: GcraSource,
    metrics: CacheMetrics,
}

/// A stored value. The bytes are shared because moka clones the value on every read and on every
/// `and_compute_with` put; the byte API copies them out only where it returns an owned `Vec`.
#[derive(Clone)]
struct MemoryCacheValue {
    bytes: Arc<Vec<u8>>,
    expires_at: Instant,
}

impl MemoryCacheValue {
    fn new(bytes: Vec<u8>, ttl_secs: u64) -> Self {
        let now = Instant::now();
        Self {
            bytes: Arc::new(bytes),
            expires_at: now
                .checked_add(Duration::from_secs(ttl_secs))
                .unwrap_or(now),
        }
    }

    fn is_expired(&self) -> bool {
        self.expires_at <= Instant::now()
    }
}

/// Bridges each value's absolute `expires_at` into moka's per-entry expiration policy.
///
/// A builder-level `time_to_live(default_ttl)` would apply one duration to every entry and
/// silently evict entries whose per-entry TTL is longer than the default (and make the whole
/// cache write-only when `default_ttl` is 0). Computing the duration from the value's own
/// `expires_at` keeps per-entry TTLs exact, matching the Redis backend's SETEX semantics.
struct MemoryCacheExpiry;

impl moka::Expiry<String, MemoryCacheValue> for MemoryCacheExpiry {
    fn expire_after_create(
        &self,
        _key: &String,
        value: &MemoryCacheValue,
        created_at: Instant,
    ) -> Option<Duration> {
        Some(value.expires_at.saturating_duration_since(created_at))
    }

    fn expire_after_update(
        &self,
        _key: &String,
        value: &MemoryCacheValue,
        updated_at: Instant,
        _duration_until_expiry: Option<Duration>,
    ) -> Option<Duration> {
        Some(value.expires_at.saturating_duration_since(updated_at))
    }
}

impl MemoryCache {
    /// Creates a memory cache with the provided default TTL in seconds, reporting to `metrics`
    /// ([`CacheMetrics::disabled`] to report nothing). Its GCRA bucket map holds
    /// [`DEFAULT_GCRA_BUCKET_CAPACITY`] live buckets; see
    /// [`with_gcra_capacity`](Self::with_gcra_capacity).
    #[must_use]
    pub fn new(default_ttl: u64, metrics: CacheMetrics) -> Self {
        Self::with_source(default_ttl, metrics, GcraSource::Backend)
    }

    /// Sets how many live GCRA buckets the map keeps. Buckets are never evicted while live, so
    /// once the map is full a new bucket is refused
    /// ([`GcraRefusal::CapacityExhausted`](crate::GcraRefusal::CapacityExhausted)), logged and
    /// counted until an existing one expires.
    ///
    /// Configure this at construction, before the cache is used or cloned: it replaces the
    /// bucket map, so buckets recorded so far are dropped and clones keep the old map.
    #[must_use]
    pub fn with_gcra_capacity(mut self, capacity: NonZeroUsize) -> Self {
        self.gcra = GcraStore::new(capacity, self.gcra_role, self.metrics.clone());
        self
    }

    /// The memory cache inside the Redis backend: its GCRA map holds the fallback buckets.
    #[cfg(feature = "redis")]
    pub(crate) fn local_fallback(default_ttl: u64, metrics: CacheMetrics) -> Self {
        Self::with_source(default_ttl, metrics, GcraSource::LocalFallback)
    }

    fn with_source(default_ttl: u64, metrics: CacheMetrics, source: GcraSource) -> Self {
        let cache = Cache::builder()
            .max_capacity(MEMORY_CACHE_MAX_BYTES)
            .weigher(|key: &String, value: &MemoryCacheValue| {
                entry_weight(key.len(), value.bytes.len())
            })
            .expire_after(MemoryCacheExpiry)
            .build();
        Self {
            cache,
            default_ttl,
            reservations: ReservationSet::new(default_ttl),
            groups: groups::GroupStore::new(default_ttl),
            gcra: GcraStore::new(DEFAULT_GCRA_BUCKET_CAPACITY, source, metrics.clone()),
            gcra_role: source,
            metrics,
        }
    }

    /// A read this cache answered: hit or miss, at TRACE only, never the key. `source` is
    /// `"memory"` for the memory backend and `"local_fallback"` inside the Redis backend.
    fn trace_lookup(&self, operation: &'static str, lookup: Lookup) {
        let source = match self.gcra_role {
            GcraSource::Backend => "memory",
            GcraSource::LocalFallback => "local_fallback",
        };
        let hit = lookup == Lookup::Hit;
        aster_forge_logging::trace!(operation, hit, source, "cache lookup");
    }

    /// Makes every group entry written so far invisible and every fill issued so far refuse: the
    /// Redis backend calls it when Redis recovers, so no fallback entry outlives the outage.
    #[cfg(feature = "redis")]
    pub(crate) fn clear_groups(&self) {
        self.groups.clear();
    }

    /// The group epoch [`clear_groups`](Self::clear_groups) advances. The Redis backend reads it
    /// before trying Redis and passes it to [`fallback_group_lookup`](Self::fallback_group_lookup),
    /// so a fallback lookup that straddles a recovery is voided by it.
    #[cfg(feature = "redis")]
    pub(crate) fn group_epoch(&self) -> u64 {
        self.groups.epoch()
    }

    /// A group lookup in the fallback store, tagged with an epoch read before Redis was tried.
    #[cfg(feature = "redis")]
    pub(crate) async fn fallback_group_lookup(
        &self,
        group: &CacheGroup,
        leaf: &str,
        epoch: u64,
    ) -> GroupLookup {
        let lookup = self.groups.lookup(group, leaf, epoch).await;
        self.trace_lookup("group_lookup", Lookup::of(lookup.value.as_ref()));
        lookup
    }

    /// One acquisition from the bucket map, without the trait's outcome wrapping.
    pub(crate) fn gcra_decide(
        &self,
        key: &str,
        limit: GcraLimit,
        clock: &dyn TimeSource,
    ) -> std::result::Result<crate::GcraDecision, GcraError> {
        self.gcra.acquire(key, limit, clock)
    }

    fn cache_value(&self, value: Vec<u8>, ttl_secs: Option<u64>) -> MemoryCacheValue {
        MemoryCacheValue::new(value, ttl_secs.unwrap_or(self.default_ttl))
    }

    /// First half of `set_bytes_if_absent`: reserves an absent key, or `None` when a live value
    /// or another reservation holds it.
    async fn reserve_absent<'a>(
        &'a self,
        key: &'a str,
        ttl_secs: Option<u64>,
    ) -> Option<ReservationGuard<'a>> {
        if self.get_bytes(key).await.is_some() {
            return None;
        }
        let guard = self.reservations.reserve_guarded(key, ttl_secs)?;
        if self.get_bytes(key).await.is_some() {
            // Lost the race to a concurrently inserted value. Dropping the guard
            // releases our reservation: keeping it would falsely block every later
            // `set_bytes_if_absent` until its TTL expired — including after the
            // winning value itself is evicted (TTL eviction never touches the set).
            return None;
        }
        Some(guard)
    }

    /// Second half of `set_bytes_if_absent`: publishes through the same per-key compute as
    /// `increment`, so a counter created after the reservation is never overwritten: whichever
    /// write runs first wins, and the outcome matches one sequential order of the two calls.
    async fn publish_reserved(
        &self,
        key: &str,
        value: Vec<u8>,
        ttl_secs: Option<u64>,
        guard: ReservationGuard<'_>,
    ) -> SetIfAbsent {
        let mut inserted = SetIfAbsent::NotClaimed;
        self.cache
            .entry(key.to_string())
            .and_compute_with(|entry| {
                let live = entry.is_some_and(|entry| !entry.value().is_expired());
                std::future::ready(if live {
                    Op::Nop
                } else {
                    inserted = SetIfAbsent::Claimed;
                    // Built under the key lock, so waiting for it does not use up the TTL.
                    Op::Put(self.cache_value(value, ttl_secs))
                })
            })
            .await;
        if inserted == SetIfAbsent::Claimed {
            // The value is published; the reservation now lives for its co-lifetime
            // with the value instead of ending with this call.
            guard.commit();
        }
        // Otherwise dropping the guard releases the reservation.
        inserted
    }

    /// Removes `key` under the per-key compute lock, returning the removed value.
    ///
    /// moka's plain `remove` and `insert` take no key lock, so they interleave with a running
    /// `and_compute_with`: an `increment` that read the counter before a plain removal writes its
    /// sum back afterwards and silently undoes the removal. Every write to the byte cache goes
    /// through `and_compute_with` instead, so it runs strictly before or after an increment.
    async fn remove_serialized(&self, key: &str) -> Option<MemoryCacheValue> {
        self.reservations.remove(key);
        match self
            .cache
            .entry(key.to_string())
            .and_compute_with(|_| std::future::ready(Op::Remove))
            .await
        {
            CompResult::Removed(entry) => Some(entry.into_value()),
            CompResult::Inserted(_)
            | CompResult::ReplacedWith(_)
            | CompResult::Unchanged(_)
            | CompResult::StillNone(_) => None,
        }
    }
}

fn entry_weight(key_len: usize, value_len: usize) -> u32 {
    let total = key_len.saturating_add(value_len);
    u32::try_from(total).unwrap_or(u32::MAX)
}

#[async_trait]
impl CacheBackend for MemoryCache {
    fn backend_name(&self) -> &'static str {
        "memory"
    }

    fn scope(&self) -> crate::CacheScope {
        crate::CacheScope::Process
    }

    async fn health_check(&self) -> Result<()> {
        Ok(())
    }

    async fn get_bytes(&self, key: &str) -> Option<Vec<u8>> {
        let value = self.cache.get(key).await.filter(|value| {
            if value.is_expired() {
                // The value expired in the sliver between moka's read and ours. moka's
                // per-entry expiry already hides the entry from future reads, so only the
                // reservation co-lifetime needs help here. Do NOT `cache.remove`: between
                // our get and that remove a concurrent `set_bytes` could insert a fresh
                // value, and the remove would silently delete it.
                self.reservations.remove(key);
                return false;
            }
            true
        });
        self.trace_lookup("get", Lookup::of(value.as_ref()));
        Some(value?.bytes.to_vec())
    }

    async fn take_bytes(&self, key: &str) -> Option<Vec<u8>> {
        let value = self
            .remove_serialized(key)
            .await
            .filter(|value| !value.is_expired());
        self.trace_lookup("take", Lookup::of(value.as_ref()));
        let value = value?;
        Some(Arc::unwrap_or_clone(value.bytes))
    }

    async fn set_bytes(&self, key: &str, value: Vec<u8>, ttl_secs: Option<u64>) {
        // Through the key lock like `remove_serialized`, so a racing increment cannot write its
        // sum over the new value. The value is built under the lock, so waiting for it does not
        // use up the TTL.
        self.cache
            .entry(key.to_string())
            .and_compute_with(|_| std::future::ready(Op::Put(self.cache_value(value, ttl_secs))))
            .await;
        // A committed reservation co-lives with the value it claimed; replacing that value
        // unconditionally makes the old reservation stale, and keeping it would refuse a later
        // `set_bytes_if_absent` until its old TTL passed.
        self.reservations.remove(key);
    }

    async fn set_bytes_if_absent(
        &self,
        key: &str,
        value: Vec<u8>,
        ttl_secs: Option<u64>,
    ) -> SetIfAbsent {
        let Some(guard) = self.reserve_absent(key, ttl_secs).await else {
            return SetIfAbsent::NotClaimed;
        };
        self.publish_reserved(key, value, ttl_secs, guard).await
    }

    async fn increment(&self, key: &str, delta: u64, ttl_secs: Option<u64>) -> Option<u64> {
        if delta > MAX_COUNTER_VALUE {
            return None;
        }
        let ttl = ttl_secs.unwrap_or(self.default_ttl);
        let mut new_value = None;
        // moka serializes compute operations per key, so concurrent increments never lose an
        // update. An existing counter keeps its `expires_at`: the TTL applies only on create.
        self.cache
            .entry(key.to_string())
            .and_compute_with(|entry| {
                let live = entry
                    .map(moka::Entry::into_value)
                    .filter(|value| !value.is_expired());
                let op = if let Some(current) = live {
                    // A non-counter value or an overflowing result leaves the entry untouched.
                    parse_counter(&current.bytes)
                        .and_then(|counter| counter.checked_add(delta))
                        .filter(|next| *next <= MAX_COUNTER_VALUE)
                        .map_or(Op::Nop, |next| {
                            new_value = Some(next);
                            Op::Put(MemoryCacheValue {
                                bytes: Arc::new(next.to_string().into_bytes()),
                                expires_at: current.expires_at,
                            })
                        })
                } else {
                    new_value = Some(delta);
                    if ttl == 0 {
                        Op::Remove
                    } else {
                        Op::Put(MemoryCacheValue::new(delta.to_string().into_bytes(), ttl))
                    }
                };
                std::future::ready(op)
            })
            .await;
        new_value
    }

    async fn check_gcra_support(
        &self,
        _eviction: crate::RedisEvictionPolicy,
    ) -> std::result::Result<(), crate::GcraStartupError> {
        // In-process buckets: no server to check, and live buckets are never evicted.
        Ok(())
    }

    async fn gcra_acquire(
        &self,
        _ready: &crate::GcraReady,
        key: &str,
        limit: GcraLimit,
        clock: &dyn TimeSource,
        _fallback: GcraFallback,
    ) -> std::result::Result<GcraOutcome, GcraError> {
        // No shared store, so the fallback never applies.
        self.gcra_decide(key, limit, clock)
            .map(|decision| GcraOutcome::new(decision, GcraSource::Backend))
    }

    async fn delete(&self, key: &str) {
        self.remove_serialized(key).await;
    }

    async fn delete_many(&self, keys: &[String]) {
        for key in keys {
            self.delete(key).await;
        }
    }

    async fn lookup_in_group(&self, group: &CacheGroup, leaf: &str) -> GroupLookup {
        let lookup = self.groups.lookup(group, leaf, self.groups.epoch()).await;
        self.trace_lookup("group_lookup", Lookup::of(lookup.value.as_ref()));
        lookup
    }

    async fn fill_in_group(
        &self,
        fill: GroupFill,
        value: Vec<u8>,
        ttl_secs: Option<u64>,
    ) -> FillOutcome {
        self.groups.fill(fill, value, ttl_secs).await
    }

    async fn delete_in_group(&self, group: &CacheGroup, leaves: &[&str]) {
        self.groups.delete(group, leaves).await;
    }

    async fn invalidate_group(&self, group: &CacheGroup) {
        self.groups.invalidate(group).await;
    }
}

#[cfg(test)]
mod tests;
