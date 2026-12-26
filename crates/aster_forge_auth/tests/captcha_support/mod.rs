//! Shared fixtures for the captcha kernel tests: a memory cache, a manual clock, a GCRA limiter
//! and deterministic providers.
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use aster_forge_auth::captcha::{Captcha, CaptchaPolicy};
use aster_forge_cache::{
    CacheBackend, CacheMetrics, CacheScope, GcraFallback, GcraLimiter, MemoryCache,
    RedisEvictionPolicy,
};
use aster_forge_captcha::{
    CaptchaKind, CaptchaProvider, CaptchaRenderPreset, ImageChallengeProvider, ImageOptions,
    IssuedImage, Result as CaptchaResult, TokenVerifier, Verdict,
};
use aster_forge_utils::net::ClientAddress;
use aster_forge_utils::reverse_dns::ReverseDns;
use aster_forge_utils::time::{ManualClock, TimeSource};
use chrono::{DateTime, TimeDelta, Utc};

pub const START: i64 = 1_800_000_123;
pub const NAMESPACE: &str = "com.example.test.captcha";
pub const ANSWER: &str = "A2B3C";

pub fn test_clock() -> ManualClock {
    ManualClock::new(at(START))
}

fn at(seconds: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(seconds, 0).expect("in range")
}

pub fn advance(clock: &ManualClock, seconds: i64) {
    clock.advance(TimeDelta::seconds(seconds));
}

pub fn memory_cache() -> Arc<dyn CacheBackend> {
    Arc::new(MemoryCache::new(60, CacheMetrics::disabled()))
}

pub async fn test_limiter(cache: Arc<dyn CacheBackend>, clock: &ManualClock) -> GcraLimiter {
    GcraLimiter::new(
        cache,
        RedisEvictionPolicy::RequireNoEviction,
        Arc::new(clock.clone()) as Arc<dyn TimeSource>,
    )
    .await
    .expect("memory limiter")
}

pub fn test_policy() -> CaptchaPolicy {
    CaptchaPolicy {
        enabled: true,
        login_required: true,
        register_required: true,
        invitation_accept_required: true,
        register_activation_resend_required: true,
        ttl: aster_forge_auth::captcha::CaptchaTtl::secs::<120>(),
        max_attempts: aster_forge_auth::captcha::CaptchaMaxAttempts::new::<3>(),
        image: ImageOptions {
            preset: CaptchaRenderPreset::Balanced,
            length: aster_forge_captcha::CaptchaLength::new::<5>(),
        },
        fallback: GcraFallback::Local,
    }
}

/// A deterministic image provider: always answers [`ANSWER`].
pub struct FixedImage;

#[async_trait::async_trait]
impl ImageChallengeProvider for FixedImage {
    async fn render(&self, _options: &ImageOptions) -> CaptchaResult<IssuedImage> {
        Ok(IssuedImage::new(ANSWER, "data:image/jpeg;base64,AAAA"))
    }
}

/// A token verifier driven by the token text: `ok` accepted, `no` rejected, anything else a
/// provider failure; counts its calls.
pub struct ScriptedVerifier {
    calls: AtomicUsize,
}

impl ScriptedVerifier {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
        })
    }

    pub fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl TokenVerifier for ScriptedVerifier {
    fn kind(&self) -> CaptchaKind {
        CaptchaKind::Turnstile
    }

    fn site_key(&self) -> &'static str {
        "site-key"
    }

    async fn verify(&self, token: &str, _source: Option<ClientAddress>) -> CaptchaResult<Verdict> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        match token {
            "ok" => Ok(Verdict::Accepted),
            "no" => Ok(Verdict::Rejected),
            _ => Err(aster_forge_captcha::CaptchaProviderError::Render(
                aster_forge_captcha::ImageRenderError::Other,
            )),
        }
    }
}

pub fn fixed_provider() -> CaptchaProvider {
    CaptchaProvider::Image(Arc::new(FixedImage))
}

pub fn token_provider(verifier: Arc<ScriptedVerifier>) -> CaptchaProvider {
    CaptchaProvider::Token(verifier)
}

pub async fn make_kernel(
    cache: Arc<dyn CacheBackend>,
    clock: &ManualClock,
    provider: CaptchaProvider,
    policy: CaptchaPolicy,
) -> Captcha {
    let limiter = test_limiter(Arc::clone(&cache), clock).await;
    Captcha::new(
        cache,
        limiter,
        Arc::new(clock.clone()) as Arc<dyn TimeSource>,
        ReverseDns::new(NAMESPACE),
        provider,
        policy,
    )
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
        if let Some((barrier, _)) = &self.barrier
            && key.contains(":challenge:")
        {
            barrier.wait().await;
        }
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.inner.get_bytes(key).await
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
