//! In-memory cache backend implementation.
//!
//! The backend is intended for local development, tests, and fallback paths where durability is not
//! required. It layers explicit per-entry expiration and a reservation set over `moka` so common
//! cache operations keep the same semantics as the Redis backend.

mod groups;

use super::{
    CacheBackend, CacheGroup, CacheMetrics, DEFAULT_GCRA_BUCKET_CAPACITY, GcraError, GcraFallback,
    GcraLimit, GcraOutcome, GcraSource, GroupFill, GroupLookup, MAX_COUNTER_VALUE, Result,
    gcra::GcraStore,
    parse_counter,
    reservation::{ReservationGuard, ReservationSet},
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
    fn trace_lookup(&self, operation: &'static str, hit: bool) {
        let source = match self.gcra_role {
            GcraSource::Backend => "memory",
            GcraSource::LocalFallback => "local_fallback",
        };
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
        self.trace_lookup("group_lookup", lookup.value.is_some());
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
    ) -> bool {
        let mut inserted = false;
        self.cache
            .entry(key.to_string())
            .and_compute_with(|entry| {
                let live = entry.is_some_and(|entry| !entry.value().is_expired());
                std::future::ready(if live {
                    Op::Nop
                } else {
                    inserted = true;
                    // Built under the key lock, so waiting for it does not use up the TTL.
                    Op::Put(self.cache_value(value, ttl_secs))
                })
            })
            .await;
        if inserted {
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
        self.trace_lookup("get", value.is_some());
        Some(value?.bytes.to_vec())
    }

    async fn take_bytes(&self, key: &str) -> Option<Vec<u8>> {
        let value = self
            .remove_serialized(key)
            .await
            .filter(|value| !value.is_expired());
        self.trace_lookup("take", value.is_some());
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
    }

    async fn set_bytes_if_absent(&self, key: &str, value: Vec<u8>, ttl_secs: Option<u64>) -> bool {
        let Some(guard) = self.reserve_absent(key, ttl_secs).await else {
            return false;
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
        self.trace_lookup("group_lookup", lookup.value.is_some());
        lookup
    }

    async fn fill_in_group(&self, fill: GroupFill, value: Vec<u8>, ttl_secs: Option<u64>) -> bool {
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
mod tests {

    /// The interleaving a stress test cannot reliably hit: an increment creates the counter after
    /// `set_bytes_if_absent` reserved the key but before it published. The insert must lose (as if
    /// the increment ran first) instead of overwriting the counter.
    #[tokio::test]
    async fn increment_between_reserve_and_publish_wins_over_the_insert() {
        let cache = MemoryCache::new(60, crate::CacheMetrics::disabled());
        let guard = cache
            .reserve_absent("key", Some(60))
            .await
            .expect("an absent key can be reserved");
        assert_eq!(cache.increment("key", 1, Some(60)).await, Some(1));
        assert!(
            !cache
                .publish_reserved("key", b"10".to_vec(), Some(60), guard)
                .await
        );
        assert_eq!(cache.get_bytes("key").await, Some(b"1".to_vec()));
        assert_eq!(cache.increment("key", 1, Some(60)).await, Some(2));
        // The losing insert released its reservation: once the counter is gone the key is free.
        cache.delete("key").await;
        assert!(
            cache
                .set_bytes_if_absent("key", b"10".to_vec(), Some(60))
                .await
        );
        assert_eq!(cache.increment("key", 1, Some(60)).await, Some(11));
    }

    /// A write that waits on the per-key compute lock longer than its TTL is still live once
    /// written: its expiry is taken under the lock, not when the call started waiting.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ttl_starts_after_the_key_lock_is_taken() {
        let cache = Arc::new(MemoryCache::new(60, crate::CacheMetrics::disabled()));
        for (key, conditional) in [("set", false), ("if-absent", true)] {
            let (locked_tx, locked_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
            let holder = tokio::spawn({
                let cache = Arc::clone(&cache);
                async move {
                    cache
                        .cache
                        .entry(key.to_string())
                        .and_compute_with(|_| async move {
                            locked_tx.send(()).unwrap();
                            release_rx.await.unwrap();
                            moka::ops::compute::Op::Nop
                        })
                        .await;
                }
            });
            locked_rx.await.unwrap();
            let writer = tokio::spawn({
                let cache = Arc::clone(&cache);
                async move {
                    if conditional {
                        assert!(
                            cache
                                .set_bytes_if_absent(key, b"value".to_vec(), Some(1))
                                .await
                        );
                    } else {
                        cache.set_bytes(key, b"value".to_vec(), Some(1)).await;
                    }
                }
            });
            // Longer than the 1-second TTL, while the writer waits on the held key lock.
            tokio::time::sleep(Duration::from_millis(1_300)).await;
            release_tx.send(()).unwrap();
            holder.await.unwrap();
            writer.await.unwrap();
            assert_eq!(cache.get_bytes(key).await, Some(b"value".to_vec()), "{key}");
        }
    }

    use super::{CacheBackend, MemoryCache, entry_weight};
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn entry_weight_counts_key_and_value_bytes() {
        assert_eq!(entry_weight(3, 5), 8);
    }

    #[test]
    fn entry_weight_saturates_at_u32_max() {
        assert_eq!(entry_weight(usize::MAX, usize::MAX), u32::MAX);
    }

    #[tokio::test]
    async fn set_bytes_if_absent_allows_one_concurrent_insert() {
        let cache = Arc::new(MemoryCache::new(60, crate::CacheMetrics::disabled()));
        let mut tasks = Vec::new();
        for _ in 0..16 {
            let cache = cache.clone();
            tasks.push(tokio::spawn(async move {
                cache
                    .set_bytes_if_absent("nonce", Vec::new(), Some(60))
                    .await
            }));
        }

        let successes = futures::future::join_all(tasks)
            .await
            .into_iter()
            .map(|result| result.expect("reservation task should not panic"))
            .filter(|inserted| *inserted)
            .count();

        assert_eq!(successes, 1);
    }

    #[tokio::test]
    async fn set_bytes_if_absent_keeps_reservation_after_successful_insert() {
        let cache = MemoryCache::new(60, crate::CacheMetrics::disabled());

        assert!(
            cache
                .set_bytes_if_absent("nonce", b"claimed".to_vec(), Some(60))
                .await
        );

        // The committed reservation outlives the call, co-living with the value.
        assert!(!cache.reservations.reserve("nonce", Some(60)));
    }

    #[tokio::test]
    async fn set_bytes_if_absent_takes_no_reservation_when_value_is_already_visible() {
        let cache = MemoryCache::new(60, crate::CacheMetrics::disabled());
        cache.set_bytes("nonce", b"plain".to_vec(), Some(60)).await;

        assert!(
            !cache
                .set_bytes_if_absent("nonce", b"claimed".to_vec(), Some(60))
                .await
        );

        // The first visibility check lost before reserving, so the key stays
        // reservable. The lose-after-reserving path releases its reservation via
        // ReservationGuard (unit-tested in the reservation module).
        assert!(cache.reservations.reserve("nonce", Some(60)));
    }

    #[tokio::test]
    async fn set_bytes_if_absent_respects_existing_set_value() {
        let cache = MemoryCache::new(60, crate::CacheMetrics::disabled());

        cache.set_bytes("nonce", b"first".to_vec(), Some(60)).await;

        assert!(
            !cache
                .set_bytes_if_absent("nonce", b"second".to_vec(), Some(60))
                .await
        );
        assert_eq!(cache.get_bytes("nonce").await, Some(b"first".to_vec()));
    }

    #[tokio::test]
    async fn set_bytes_respects_entry_ttl() {
        let cache = MemoryCache::new(60, crate::CacheMetrics::disabled());

        cache.set_bytes("short", b"value".to_vec(), Some(0)).await;

        assert_eq!(cache.get_bytes("short").await, None);
    }

    #[test]
    fn expiry_derives_duration_from_absolute_expires_at() {
        use moka::Expiry;

        let expiry = super::MemoryCacheExpiry;
        let value = super::MemoryCacheValue::new(b"value".to_vec(), 60);
        let zero_ttl = super::MemoryCacheValue::new(b"value".to_vec(), 0);
        // moka passes its insertion instant, which always follows value construction.
        let created_at = std::time::Instant::now();

        let ttl = expiry
            .expire_after_create(&"key".to_string(), &value, created_at)
            .expect("entry should carry an expiration");
        assert!(ttl > Duration::from_secs(59) && ttl <= Duration::from_mins(1));

        // A zero-TTL value is already expired at insertion, so no lifetime remains.
        assert_eq!(
            expiry.expire_after_create(&"key".to_string(), &zero_ttl, created_at),
            Some(Duration::ZERO)
        );
    }

    #[tokio::test]
    async fn per_entry_ttl_outlives_shorter_default_ttl() {
        let cache = MemoryCache::new(1, crate::CacheMetrics::disabled());
        cache.set_bytes("default", b"default".to_vec(), None).await;
        cache.set_bytes("long", b"long".to_vec(), Some(2)).await;

        // moka's expiration clock is real time, so this test must really wait.
        tokio::time::sleep(Duration::from_millis(1_100)).await;

        // The M1 bug: a builder-level time_to_live evicted "long" at the 1s default even
        // though its per-entry TTL is 2s.
        assert_eq!(cache.get_bytes("default").await, None);
        assert_eq!(cache.get_bytes("long").await, Some(b"long".to_vec()));

        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(cache.get_bytes("long").await, None);
    }

    #[tokio::test]
    async fn zero_default_ttl_still_stores_explicit_entry_ttl() {
        let cache = MemoryCache::new(0, crate::CacheMetrics::disabled());

        cache
            .set_bytes("explicit", b"value".to_vec(), Some(60))
            .await;
        cache.set_bytes("implicit", b"value".to_vec(), None).await;

        // Before per-entry expiry, time_to_live(0) made the whole cache write-only.
        assert_eq!(cache.get_bytes("explicit").await, Some(b"value".to_vec()));
        assert_eq!(cache.get_bytes("implicit").await, None);
    }

    #[tokio::test]
    async fn set_bytes_if_absent_can_replace_expired_entry() {
        let cache = MemoryCache::new(60, crate::CacheMetrics::disabled());

        cache.set_bytes("nonce", b"expired".to_vec(), Some(0)).await;

        assert!(
            cache
                .set_bytes_if_absent("nonce", b"fresh".to_vec(), Some(60))
                .await
        );
        assert_eq!(cache.get_bytes("nonce").await, Some(b"fresh".to_vec()));
    }

    #[tokio::test]
    async fn take_bytes_consumes_existing_entry_once() {
        let cache = MemoryCache::new(60, crate::CacheMetrics::disabled());

        cache
            .set_bytes("challenge", b"value".to_vec(), Some(60))
            .await;

        assert_eq!(cache.take_bytes("challenge").await, Some(b"value".to_vec()));
        assert_eq!(cache.take_bytes("challenge").await, None);
        assert_eq!(cache.get_bytes("challenge").await, None);
    }

    #[tokio::test]
    async fn take_bytes_returns_none_for_missing_or_expired_entry() {
        let cache = MemoryCache::new(60, crate::CacheMetrics::disabled());

        assert_eq!(cache.take_bytes("missing").await, None);
        cache.set_bytes("expired", b"value".to_vec(), Some(0)).await;

        assert_eq!(cache.take_bytes("expired").await, None);
        assert_eq!(cache.get_bytes("expired").await, None);
    }

    #[tokio::test]
    async fn take_bytes_allows_one_concurrent_consumer() {
        let cache = Arc::new(MemoryCache::new(60, crate::CacheMetrics::disabled()));
        cache
            .set_bytes("challenge", b"value".to_vec(), Some(60))
            .await;
        let mut tasks = Vec::new();
        for _ in 0..16 {
            let cache = cache.clone();
            tasks.push(tokio::spawn(
                async move { cache.take_bytes("challenge").await },
            ));
        }

        let values = futures::future::join_all(tasks)
            .await
            .into_iter()
            .map(|result| result.expect("take task should not panic"))
            .collect::<Vec<_>>();

        assert_eq!(
            values
                .iter()
                .filter(|value| value.as_deref() == Some(b"value".as_slice()))
                .count(),
            1
        );
        assert_eq!(values.iter().filter(|value| value.is_none()).count(), 15);
    }

    #[tokio::test]
    async fn delete_many_removes_only_requested_entries() {
        let cache = MemoryCache::new(60, crate::CacheMetrics::disabled());
        cache.set_bytes("remove:1", b"one".to_vec(), Some(60)).await;
        cache.set_bytes("remove:2", b"two".to_vec(), Some(60)).await;
        cache.set_bytes("keep", b"keep".to_vec(), Some(60)).await;

        cache
            .delete_many(&[
                "remove:1".to_string(),
                "remove:2".to_string(),
                "remove:2".to_string(),
                "missing".to_string(),
            ])
            .await;
        cache.delete_many(&[]).await;

        assert_eq!(cache.get_bytes("remove:1").await, None);
        assert_eq!(cache.get_bytes("remove:2").await, None);
        assert_eq!(cache.get_bytes("keep").await, Some(b"keep".to_vec()));
    }

    fn gcra_limit(period: Duration, burst: u32) -> crate::GcraLimit {
        crate::GcraLimit::new(period, std::num::NonZeroU32::new(burst).unwrap()).unwrap()
    }

    const T0: u64 = 1_800_000_000_000_000;

    /// Review regression (round 4 minors 4–6, round 3): the byte API cannot reach a bucket.
    /// Writing, reading, taking, deleting or invalidating the same name leaves a spent bucket
    /// spent, and a bucket never appears through `get_bytes`.
    #[tokio::test]
    async fn gcra_buckets_are_out_of_reach_of_the_byte_api() {
        let cache = MemoryCache::new(3_600, crate::CacheMetrics::disabled());
        let clock = crate::gcra::tests::manual_clock(T0);
        let limit = gcra_limit(Duration::from_mins(1), 1);
        let ready = crate::GcraReady::for_tests();
        let acquire =
            || cache.gcra_acquire(&ready, "bucket", limit, &clock, crate::GcraFallback::Refuse);
        assert!(acquire().await.unwrap().is_allowed());
        assert_eq!(
            cache.get_bytes("bucket").await,
            None,
            "invisible to the byte API"
        );
        cache.set_bytes("bucket", b"0".to_vec(), Some(60)).await;
        assert!(
            cache
                .set_bytes_if_absent("other", b"0".to_vec(), Some(60))
                .await
        );
        assert_eq!(cache.take_bytes("bucket").await, Some(b"0".to_vec()));
        cache.set_bytes("bucket", b"1".to_vec(), Some(60)).await;
        cache.delete("bucket").await;
        cache.delete_many(&["bucket".to_string()]).await;
        cache
            .invalidate_group(&crate::CacheGroup::new("bucket"))
            .await;
        assert_eq!(cache.increment("bucket", 1, Some(60)).await, Some(1));
        let after = acquire().await.unwrap();
        assert_eq!(
            after.decision(),
            crate::GcraDecision::Limited {
                retry_after: Duration::from_mins(1)
            },
            "the bucket stayed spent"
        );
        assert_eq!(after.source(), crate::GcraSource::Backend);
    }

    /// The capacity set at construction applies; the default is documented elsewhere.
    #[tokio::test]
    async fn gcra_capacity_is_set_at_construction() {
        let cache = MemoryCache::new(3_600, crate::CacheMetrics::disabled())
            .with_gcra_capacity(std::num::NonZeroUsize::new(2).unwrap());
        let clock = crate::gcra::tests::manual_clock(T0);
        let limit = gcra_limit(Duration::from_mins(1), 1);
        for key in ["a", "b"] {
            assert!(
                cache
                    .gcra_acquire(
                        &crate::GcraReady::for_tests(),
                        key,
                        limit,
                        &clock,
                        crate::GcraFallback::Local
                    )
                    .await
                    .unwrap()
                    .is_allowed()
            );
        }
        assert_eq!(
            cache
                .gcra_acquire(
                    &crate::GcraReady::for_tests(),
                    "c",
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
    }
}
