//! Memory-only fixtures of the captcha kernel tests: the suite-wide namespace, a memory cache,
//! a counting/barrier/clock-advancing cache wrapper.
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use aster_forge_auth::captcha::{Captcha, CaptchaPolicy};
use aster_forge_cache::{
    CacheBackend, CacheMetrics, CacheScope, GcraFallback, MemoryCache, RedisEvictionPolicy,
};
use aster_forge_captcha::CaptchaProvider;
use aster_forge_utils::reverse_dns::ReverseDns;
use aster_forge_utils::time::{ManualClock, TimeSource};

use super::captcha_support::{advance, make_kernel_in};

pub const NAMESPACE: &str = "com.astercosm.forge.captcha.test";

pub fn memory_cache() -> Arc<dyn CacheBackend> {
    Arc::new(MemoryCache::new(60, CacheMetrics::disabled()))
}

/// A kernel under the suite-wide [`NAMESPACE`] (memory tests only).
pub async fn make_kernel(
    cache: Arc<dyn CacheBackend>,
    clock: &ManualClock,
    provider: CaptchaProvider,
    policy: CaptchaPolicy,
) -> Captcha {
    make_kernel_in(cache, clock, provider, policy, ReverseDns::new(NAMESPACE)).await
}

/// A cache wrapper that counts reads and writes and can hold the first `get_bytes` of a
/// challenge key until `parties` readers arrive.
pub struct CountingCache {
    inner: Arc<dyn CacheBackend>,
    reads: AtomicUsize,
    writes: AtomicUsize,
    deletes: AtomicUsize,
    barrier: Option<(Arc<tokio::sync::Barrier>, usize)>,
    /// When set, the clock moves by this many seconds on the first `take_bytes` of a record
    /// (the take that completes after the deadline).
    advance_on_take: Option<(ManualClock, i64)>,
}

impl CountingCache {
    pub fn new(inner: Arc<dyn CacheBackend>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            reads: AtomicUsize::new(0),
            writes: AtomicUsize::new(0),
            deletes: AtomicUsize::new(0),
            barrier: None,
            advance_on_take: None,
        })
    }

    /// The first `get_bytes` calls on a challenge key wait until `parties` of them arrive.
    pub fn with_read_barrier(inner: Arc<dyn CacheBackend>, parties: usize) -> Arc<Self> {
        Arc::new(Self {
            inner,
            reads: AtomicUsize::new(0),
            writes: AtomicUsize::new(0),
            deletes: AtomicUsize::new(0),
            barrier: Some((Arc::new(tokio::sync::Barrier::new(parties)), parties)),
            advance_on_take: None,
        })
    }

    /// Advances `clock` by `seconds` when the kernel atomically takes a challenge record: the
    /// take then completes past the record's `expires_at`.
    pub fn watching_clock(
        inner: Arc<dyn CacheBackend>,
        clock: &ManualClock,
        seconds: i64,
    ) -> Arc<Self> {
        Arc::new(Self {
            inner,
            reads: AtomicUsize::new(0),
            writes: AtomicUsize::new(0),
            deletes: AtomicUsize::new(0),
            barrier: None,
            advance_on_take: Some((clock.clone(), seconds)),
        })
    }

    pub fn reads(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }

    pub fn writes(&self) -> usize {
        self.writes.load(Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl CacheBackend for CountingCache {
    fn backend_name(&self) -> &'static str {
        "counting"
    }

    fn scope(&self) -> CacheScope {
        self.inner.scope()
    }

    async fn health_check(&self) -> aster_forge_cache::Result<()> {
        self.inner.health_check().await
    }

    async fn get_bytes(&self, key: &str) -> Option<Vec<u8>> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        let value = self.inner.get_bytes(key).await;
        // Wait after the read: both requests hold the same live record when they continue into
        // the budget and the consume, so the race is on the record both read.
        if let Some((barrier, _)) = &self.barrier
            && key.contains(":challenge:")
        {
            barrier.wait().await;
        }
        value
    }

    async fn take_bytes(&self, key: &str) -> Option<Vec<u8>> {
        let value = self.inner.take_bytes(key).await;
        if value.is_some()
            && let Some((clock, seconds)) = &self.advance_on_take
            && key.contains(":challenge:")
        {
            advance(clock, *seconds);
        }
        value
    }

    async fn set_bytes(&self, key: &str, value: Vec<u8>, ttl_secs: Option<u64>) {
        self.writes.fetch_add(1, Ordering::SeqCst);
        self.inner.set_bytes(key, value, ttl_secs).await;
    }

    async fn set_bytes_if_absent(
        &self,
        key: &str,
        value: Vec<u8>,
        ttl_secs: Option<u64>,
    ) -> aster_forge_cache::SetIfAbsent {
        self.inner.set_bytes_if_absent(key, value, ttl_secs).await
    }

    async fn increment(&self, key: &str, delta: u64, ttl_secs: Option<u64>) -> Option<u64> {
        self.inner.increment(key, delta, ttl_secs).await
    }

    async fn check_gcra_support(
        &self,
        eviction: RedisEvictionPolicy,
    ) -> std::result::Result<(), aster_forge_cache::GcraStartupError> {
        self.inner.check_gcra_support(eviction).await
    }

    async fn gcra_acquire(
        &self,
        ready: &aster_forge_cache::GcraReady,
        key: &str,
        limit: aster_forge_cache::GcraLimit,
        clock: &dyn TimeSource,
        fallback: GcraFallback,
    ) -> std::result::Result<aster_forge_cache::GcraOutcome, aster_forge_cache::GcraError> {
        self.inner
            .gcra_acquire(ready, key, limit, clock, fallback)
            .await
    }

    async fn delete(&self, key: &str) {
        self.deletes.fetch_add(1, Ordering::SeqCst);
        self.inner.delete(key).await;
    }

    async fn lookup_in_group(
        &self,
        group: &aster_forge_cache::CacheGroup,
        leaf: &str,
    ) -> aster_forge_cache::GroupLookup {
        self.inner.lookup_in_group(group, leaf).await
    }

    async fn fill_in_group(
        &self,
        fill: aster_forge_cache::GroupFill,
        value: Vec<u8>,
        ttl_secs: Option<u64>,
    ) -> aster_forge_cache::FillOutcome {
        self.inner.fill_in_group(fill, value, ttl_secs).await
    }

    async fn delete_in_group(&self, group: &aster_forge_cache::CacheGroup, leaves: &[&str]) {
        self.inner.delete_in_group(group, leaves).await;
    }

    async fn invalidate_group(&self, group: &aster_forge_cache::CacheGroup) {
        self.inner.invalidate_group(group).await;
    }
}
