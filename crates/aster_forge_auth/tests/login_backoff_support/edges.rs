//! Clamping, shared caches, custom policies, clock edges and late writes.

use super::*;

/// `retry_after_seconds` never exceeds the policy's maximum delay (and so never
/// `BackoffSecondsBounds::MAX`), even when an instance whose clock runs ahead wrote the deadline.
pub async fn retry_after_is_clamped_to_the_maximum_delay(
    cache: Arc<dyn CacheBackend>,
    namespace: &ReverseDns,
) {
    let ahead = clock_at(START + 100);
    let behind = clock_at(START);
    let fast = backoff_at(&cache, namespace, &ahead).await;
    let slow = backoff_at(&cache, namespace, &behind).await;
    let alice = key("alice", "198.51.100.7");
    for _ in 0..3 {
        fast.record_failure(&alice).await;
    }
    assert_eq!(fast.check(&alice).await, backoff(2));
    let seen = slow.check(&alice).await;
    assert_eq!(seen, backoff(60), "102 s ahead, clamped to the 60 s cap");
    let LoginBackoffDecision::Backoff {
        retry_after_seconds,
    } = seen
    else {
        unreachable!()
    };
    assert!((1..=BackoffSecondsBounds::MAX).contains(&retry_after_seconds));
}

/// Two instances sharing a cache share buckets (as two servers on one Redis do), including the
/// success reset.
pub async fn instances_sharing_a_cache_share_buckets(
    cache: Arc<dyn CacheBackend>,
    namespace: &ReverseDns,
) {
    let clock = clock_at(START);
    let first = backoff_at(&cache, namespace, &clock).await;
    let second = backoff_at(&cache, namespace, &clock).await;
    let alice = key("alice", "198.51.100.7");
    first.record_failure(&alice).await;
    second.record_failure(&alice).await;
    assert_eq!(first.record_failure(&alice).await, backoff(2));
    assert_eq!(second.check(&alice).await, backoff(2));
    second.record_success(&alice).await;
    assert_eq!(first.check(&alice).await, Allowed);

    // Another namespace is another surface with its own buckets.
    let other_namespace = namespace.join("other").unwrap();
    let other = backoff_at(&cache, &other_namespace, &clock).await;
    for _ in 0..3 {
        first.record_failure(&alice).await;
    }
    assert_eq!(other.check(&alice).await, Allowed);
}

/// A custom policy follows its own threshold, window and cap.
pub async fn custom_policy(cache: Arc<dyn CacheBackend>, namespace: &ReverseDns) {
    let window = 10;
    let epoch_start = (START / window + 1) * window;
    let clock = clock_at(epoch_start);
    let policy = LoginBackoffPolicy::new(
        aster_forge_auth::credentials::BackoffThreshold::new::<1>(),
        aster_forge_auth::credentials::BackoffSeconds::secs::<10>(),
        aster_forge_auth::credentials::BackoffSeconds::secs::<1>(),
        aster_forge_auth::credentials::BackoffSeconds::secs::<4>(),
        LoginBackoffPolicy::default().account_limit(),
    )
    .unwrap();
    let guard = LoginBackoff::new(
        Arc::clone(&cache),
        aster_forge_cache::GcraLimiter::new(
            std::sync::Arc::new(aster_forge_cache::MemoryCache::new(
                60,
                aster_forge_cache::CacheMetrics::disabled(),
            )),
            aster_forge_cache::RedisEvictionPolicy::RequireNoEviction,
            std::sync::Arc::new(aster_forge_utils::time::SystemClock),
        )
        .await
        .unwrap(),
        namespace.clone(),
        policy,
        Arc::new(clock.clone()),
    );
    let alice = key("alice", "198.51.100.7");
    for expected in [1, 2, 4, 4] {
        assert_eq!(guard.record_failure(&alice).await, backoff(expected));
        clock.advance(TimeDelta::seconds(i64::try_from(expected).unwrap()));
        assert_eq!(guard.check(&alice).await, Allowed);
    }
    // Two epochs later every earlier failure has expired.
    clock.set(at(epoch_start + 3 * window));
    assert_eq!(guard.record_failure(&alice).await, backoff(1));
}

/// A clock that steps backwards keeps counting in its epoch, and a clock before the Unix epoch
/// fails open without touching the cache at all.
pub async fn clock_edge_cases(cache: Arc<dyn CacheBackend>, namespace: &ReverseDns) {
    let clock = clock_at(START + 100);
    let guard = backoff_at(&cache, namespace, &clock).await;
    let alice = key("alice", "198.51.100.7");
    guard.record_failure(&alice).await;
    guard.record_failure(&alice).await;
    clock.set(at(START + 90));
    assert_eq!(guard.record_failure(&alice).await, backoff(2));

    let (counted, counts) = counting(Arc::clone(&cache));
    let before_epoch = clock_at(-5);
    let broken = backoff_at(&counted, namespace, &before_epoch).await;
    let bob = key("bobby", "198.51.100.7");
    for _ in 0..5 {
        assert_eq!(broken.record_failure(&bob).await, Allowed);
    }
    assert_eq!(broken.check(&bob).await, Allowed);
    broken.record_success(&bob).await;
    assert_eq!(
        counts.snapshot(),
        [0, 0, 0, 0, 0],
        "nothing read or written"
    );
    assert_eq!(guard.record_failure(&bob).await, Allowed);
}

/// Cache proxy whose first `set_bytes` (a backoff write) parks until released, to force a
/// writer that counted fewer failures to land after one that counted more.
struct ParkFirstBackoffWrite {
    inner: Arc<dyn CacheBackend>,
    parked: tokio::sync::Notify,
    release: tokio::sync::Semaphore,
    first: AtomicBool,
}

#[async_trait::async_trait]
impl CacheBackend for ParkFirstBackoffWrite {
    fn backend_name(&self) -> &'static str {
        "park-first-write"
    }
    fn scope(&self) -> aster_forge_cache::CacheScope {
        self.inner.scope()
    }

    async fn health_check(&self) -> aster_forge_cache::Result<()> {
        self.inner.health_check().await
    }

    async fn get_bytes(&self, key: &str) -> Option<Vec<u8>> {
        self.inner.get_bytes(key).await
    }

    async fn take_bytes(&self, key: &str) -> Option<Vec<u8>> {
        self.inner.take_bytes(key).await
    }

    async fn set_bytes(&self, key: &str, value: Vec<u8>, ttl_secs: Option<u64>) {
        if self.first.swap(false, Ordering::SeqCst) {
            self.parked.notify_one();
            self.release.acquire().await.unwrap().forget();
        }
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
        eviction: aster_forge_cache::RedisEvictionPolicy,
    ) -> Result<(), aster_forge_cache::GcraStartupError> {
        self.inner.check_gcra_support(eviction).await
    }

    async fn gcra_acquire(
        &self,
        ready: &aster_forge_cache::GcraReady,
        key: &str,
        limit: aster_forge_cache::GcraLimit,
        clock: &dyn aster_forge_utils::time::TimeSource,
        fallback: aster_forge_cache::GcraFallback,
    ) -> Result<aster_forge_cache::GcraOutcome, aster_forge_cache::GcraError> {
        self.inner
            .gcra_acquire(ready, key, limit, clock, fallback)
            .await
    }

    async fn delete(&self, key: &str) {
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

/// The third failure parks after counting and before writing its 2 s deadline while the fourth
/// writes 4 s: the deadline written last is left (2 s), but the count is exact, so the next
/// failure applies the fifth step (8 s).
pub async fn a_late_deadline_write_never_loses_the_count(
    cache: Arc<dyn CacheBackend>,
    namespace: &ReverseDns,
) {
    let proxy = Arc::new(ParkFirstBackoffWrite {
        inner: cache,
        parked: tokio::sync::Notify::new(),
        release: tokio::sync::Semaphore::new(0),
        first: AtomicBool::new(true),
    });
    let clock = clock_at(START);
    let guard = LoginBackoff::new(
        Arc::clone(&proxy) as Arc<dyn CacheBackend>,
        aster_forge_cache::GcraLimiter::new(
            std::sync::Arc::new(aster_forge_cache::MemoryCache::new(
                60,
                aster_forge_cache::CacheMetrics::disabled(),
            )),
            aster_forge_cache::RedisEvictionPolicy::RequireNoEviction,
            std::sync::Arc::new(aster_forge_utils::time::SystemClock),
        )
        .await
        .unwrap(),
        namespace.clone(),
        LoginBackoffPolicy::default(),
        Arc::new(clock.clone()),
    );
    let alice = key("alice", "198.51.100.7");
    guard.record_failure(&alice).await;
    guard.record_failure(&alice).await;

    let parked = proxy.parked.notified();
    let slow = tokio::spawn({
        let guard = guard.clone();
        let alice = alice.clone();
        async move { guard.record_failure(&alice).await }
    });
    parked.await;
    assert_eq!(guard.record_failure(&alice).await, backoff(4));
    proxy.release.add_permits(1);
    assert_eq!(slow.await.unwrap(), backoff(2));
    assert_eq!(
        guard.check(&alice).await,
        backoff(2),
        "the last write is left"
    );
    clock.advance(TimeDelta::seconds(2));
    assert_eq!(
        guard.record_failure(&alice).await,
        backoff(8),
        "the count stayed exact"
    );
}

/// Two instances share a cache, one clock 15 s behind the other, across an epoch boundary: the
/// slow instance still counts the failures the fast one wrote in the next epoch, and its success
/// reset clears them.
pub async fn clock_skew_across_an_epoch_boundary(
    cache: Arc<dyn CacheBackend>,
    namespace: &ReverseDns,
) {
    let boundary = (START / WINDOW + 1) * WINDOW;
    let fast_clock = clock_at(boundary + 10);
    let slow_clock = clock_at(boundary - 5);
    let fast = backoff_at(&cache, namespace, &fast_clock).await;
    let slow = backoff_at(&cache, namespace, &slow_clock).await;
    let alice = key("alice", "198.51.100.7");

    assert_eq!(fast.record_failure(&alice).await, Allowed);
    assert_eq!(fast.record_failure(&alice).await, Allowed);
    assert_eq!(
        slow.record_failure(&alice).await,
        backoff(2),
        "failures stamped in the next epoch still count"
    );

    slow.record_success(&alice).await;
    assert_eq!(fast.check(&alice).await, Allowed);
    assert_eq!(fast.record_failure(&alice).await, Allowed);
    assert_eq!(
        fast.record_failure(&alice).await,
        Allowed,
        "the success reset cleared the next epoch's slots too"
    );

    // A single clock stepping back across the boundary behaves the same.
    let stepping = clock_at(boundary + 3);
    let guard = backoff_at(&cache, namespace, &stepping).await;
    let bob = key("bobby", "198.51.100.7");
    guard.record_failure(&bob).await;
    guard.record_failure(&bob).await;
    stepping.set(at(boundary - 3));
    assert_eq!(guard.record_failure(&bob).await, backoff(2));
}

/// A `record_failure` dropped after claiming its slot but before writing its backoff still counts
/// the failure; the bucket stays open until the next failure writes the longer backoff.
pub async fn cancelled_failure_counts_without_a_backoff(
    cache: Arc<dyn CacheBackend>,
    namespace: &ReverseDns,
) {
    let proxy = Arc::new(ParkFirstBackoffWrite {
        inner: cache,
        parked: tokio::sync::Notify::new(),
        release: tokio::sync::Semaphore::new(0),
        first: AtomicBool::new(true),
    });
    let guard = LoginBackoff::new(
        Arc::clone(&proxy) as Arc<dyn CacheBackend>,
        aster_forge_cache::GcraLimiter::new(
            std::sync::Arc::new(aster_forge_cache::MemoryCache::new(
                60,
                aster_forge_cache::CacheMetrics::disabled(),
            )),
            aster_forge_cache::RedisEvictionPolicy::RequireNoEviction,
            std::sync::Arc::new(aster_forge_utils::time::SystemClock),
        )
        .await
        .unwrap(),
        namespace.clone(),
        LoginBackoffPolicy::default(),
        Arc::new(clock_at(START)),
    );
    let alice = key("alice", "198.51.100.7");
    guard.record_failure(&alice).await;
    guard.record_failure(&alice).await;

    let parked = proxy.parked.notified();
    let cancelled = tokio::spawn({
        let guard = guard.clone();
        let alice = alice.clone();
        async move { guard.record_failure(&alice).await }
    });
    parked.await;
    cancelled.abort();
    assert!(cancelled.await.unwrap_err().is_cancelled());

    assert_eq!(guard.check(&alice).await, Allowed);
    assert_eq!(
        guard.record_failure(&alice).await,
        backoff(4),
        "the cancelled failure was counted"
    );
    assert_eq!(guard.check(&alice).await, backoff(4));
}

/// A source that keeps failing at the cap, one failure per capped backoff, stays at the cap: an
/// epoch has room for all of them, so when the earliest leave the window the later ones still
/// count instead of handing out a fresh budget.
pub async fn source_failing_at_the_cap_stays_at_the_cap(
    cache: Arc<dyn CacheBackend>,
    namespace: &ReverseDns,
) {
    let window = 10;
    let epoch_start = (START / window + 1) * window;
    let clock = clock_at(epoch_start);
    let policy = LoginBackoffPolicy::new(
        aster_forge_auth::credentials::BackoffThreshold::new::<3>(),
        aster_forge_auth::credentials::BackoffSeconds::secs::<10>(),
        aster_forge_auth::credentials::BackoffSeconds::secs::<1>(),
        aster_forge_auth::credentials::BackoffSeconds::secs::<1>(),
        LoginBackoffPolicy::default().account_limit(),
    )
    .unwrap();
    let guard = LoginBackoff::new(
        Arc::clone(&cache),
        aster_forge_cache::GcraLimiter::new(
            std::sync::Arc::new(aster_forge_cache::MemoryCache::new(
                60,
                aster_forge_cache::CacheMetrics::disabled(),
            )),
            aster_forge_cache::RedisEvictionPolicy::RequireNoEviction,
            std::sync::Arc::new(aster_forge_utils::time::SystemClock),
        )
        .await
        .unwrap(),
        namespace.clone(),
        policy,
        Arc::new(clock.clone()),
    );
    let alice = key("alice", "198.51.100.7");

    assert_eq!(guard.record_failure(&alice).await, Allowed);
    assert_eq!(guard.record_failure(&alice).await, Allowed);
    assert_eq!(guard.record_failure(&alice).await, backoff(1));
    // One failure per second as each 1 s backoff ends, all in the same (full) epoch.
    for second in 1..window {
        clock.set(at(epoch_start + second));
        assert_eq!(guard.check(&alice).await, Allowed);
        assert_eq!(guard.record_failure(&alice).await, backoff(1), "{second}");
    }
    // Next epoch: the three failures at second 0 have left the window, seconds 1..=9 have not.
    clock.set(at(epoch_start + window));
    assert_eq!(
        guard.record_failure(&alice).await,
        backoff(1),
        "recent failures from the full epoch still count"
    );
    // A full window after the last of them, the source starts over.
    clock.set(at(epoch_start + 2 * window + 1));
    assert_eq!(guard.record_failure(&alice).await, Allowed);
}

/// The longest window and delay a policy accepts become cache TTLs every backend can represent:
/// the backoff still engages and lasts instead of expiring at once.
pub async fn longest_accepted_durations_still_back_off(
    cache: Arc<dyn CacheBackend>,
    namespace: &ReverseDns,
) {
    let longest = BackoffSecondsBounds::MAX;
    let initial = longest.div_ceil(1 << aster_forge_auth::credentials::MAX_LOGIN_BACKOFF_DOUBLINGS);
    let policy = LoginBackoffPolicy::new(
        aster_forge_auth::credentials::BackoffThreshold::new::<3>(),
        aster_forge_auth::credentials::BackoffSeconds::try_from(longest).unwrap(),
        aster_forge_auth::credentials::BackoffSeconds::try_from(initial).unwrap(),
        aster_forge_auth::credentials::BackoffSeconds::try_from(longest).unwrap(),
        LoginBackoffPolicy::default().account_limit(),
    )
    .unwrap();
    let clock = clock_at(START);
    let guard = LoginBackoff::new(
        Arc::clone(&cache),
        aster_forge_cache::GcraLimiter::new(
            std::sync::Arc::new(aster_forge_cache::MemoryCache::new(
                60,
                aster_forge_cache::CacheMetrics::disabled(),
            )),
            aster_forge_cache::RedisEvictionPolicy::RequireNoEviction,
            std::sync::Arc::new(aster_forge_utils::time::SystemClock),
        )
        .await
        .unwrap(),
        namespace.clone(),
        policy,
        Arc::new(clock.clone()),
    );
    let alice = key("alice", "198.51.100.7");
    guard.record_failure(&alice).await;
    guard.record_failure(&alice).await;
    assert_eq!(guard.record_failure(&alice).await, backoff(initial));
    assert_eq!(guard.check(&alice).await, backoff(initial));
    clock.advance(TimeDelta::seconds(i64::try_from(initial).unwrap()));
    assert_eq!(guard.record_failure(&alice).await, backoff(initial * 2));
    assert_eq!(guard.check(&alice).await, backoff(initial * 2));
}

/// With the default policy, a source that fails every time its backoff ends ramps to 60 s and
/// then gets exactly 60 s for three whole windows, across epoch boundaries: each epoch has room
/// for every failure it admits.
pub async fn default_policy_holds_a_persistent_source_at_the_cap(
    cache: Arc<dyn CacheBackend>,
    namespace: &ReverseDns,
) {
    let clock = clock_at(START);
    let guard = backoff_at(&cache, namespace, &clock).await;
    let alice = key("alice", "198.51.100.7");
    guard.record_failure(&alice).await;
    guard.record_failure(&alice).await;
    let mut delay = 0;
    for expected in [2, 4, 8, 16, 32, 60] {
        clock.advance(TimeDelta::seconds(delay));
        assert_eq!(guard.record_failure(&alice).await, backoff(expected));
        delay = i64::try_from(expected).unwrap();
    }
    let end = seconds_of(&clock) + 3 * WINDOW;
    while seconds_of(&clock) < end {
        clock.advance(TimeDelta::seconds(60));
        assert_eq!(guard.check(&alice).await, Allowed);
        assert_eq!(
            guard.record_failure(&alice).await,
            backoff(60),
            "{} s after the start",
            seconds_of(&clock) - START
        );
    }
}
