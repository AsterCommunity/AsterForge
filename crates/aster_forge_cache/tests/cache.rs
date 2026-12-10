//! Integration coverage for cache backend construction and runtime semantics.
//!
//! These tests exercise the public factory and trait-object API instead of private implementation
//! details. The Redis test uses a real container so fallback behavior and wire-level round trips
//! stay aligned with production dependencies.

use aster_forge_cache::{
    CacheBackend, CacheBackendFailurePolicy, CacheConfig, CacheEndpoint, CacheExt, create_cache,
};
#[cfg(feature = "redis")]
use aster_forge_test::{redis::RedisTestContainer, suite::TestContainerSuite};
use std::sync::Arc;
#[cfg(feature = "redis")]
use tokio::time::{Duration, Instant, sleep};

/// The configured backend, or the test fails: no policy falls back here.
async fn configured_cache(config: &CacheConfig) -> Arc<dyn CacheBackend> {
    create_cache(
        config,
        CacheBackendFailurePolicy::ReturnError,
        aster_forge_cache::CacheMetrics::disabled(),
    )
    .await
    .expect("the configured cache builds")
}

fn cache_config(backend: &str, default_ttl: u64) -> CacheConfig {
    CacheConfig {
        backend: backend.to_string(),
        endpoint: CacheEndpoint::default(),
        default_ttl,
    }
}

#[cfg(feature = "redis")]
fn test_suite() -> &'static TestContainerSuite {
    static SUITE: std::sync::OnceLock<TestContainerSuite> = std::sync::OnceLock::new();
    SUITE.get_or_init(|| TestContainerSuite::new("asterforge-cache"))
}

/// The shared container keeps data across runs, so keys must be unique per test process.
#[cfg(feature = "redis")]
fn unique_key(name: &str) -> String {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    format!(
        "asterforge-cache-test:{}:{}:{name}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    )
}

#[cfg(feature = "redis")]
async fn wait_for_redis_cache(endpoint: String) -> Arc<dyn aster_forge_cache::CacheBackend> {
    let deadline = Instant::now() + Duration::from_secs(10);
    let config = CacheConfig {
        backend: " ReDiS ".to_string(),
        endpoint: endpoint.into(),
        default_ttl: 60,
    };

    loop {
        if let Ok(cache) = create_cache(
            &config,
            CacheBackendFailurePolicy::ReturnError,
            aster_forge_cache::CacheMetrics::disabled(),
        )
        .await
        {
            return cache;
        }
        assert!(
            Instant::now() < deadline,
            "Redis test container did not accept cache connections before timeout"
        );
        sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test]
async fn test_create_cache_memory_backend_preserves_runtime_semantics() {
    let cache = configured_cache(&cache_config("memory", 60)).await;

    assert_eq!(cache.backend_name(), "memory");
    cache.health_check().await.unwrap();
    cache.set_bytes("stored", b"value".to_vec(), Some(60)).await;
    assert_eq!(cache.get_bytes("stored").await, Some(b"value".to_vec()));
    assert_eq!(cache.take_bytes("stored").await, Some(b"value".to_vec()));
    assert_eq!(cache.take_bytes("stored").await, None);
    assert!(
        cache
            .set_bytes_if_absent("reservation", b"first".to_vec(), Some(60))
            .await
    );
    assert!(
        !cache
            .set_bytes_if_absent("reservation", b"second".to_vec(), Some(60))
            .await
    );

    cache.delete("reservation").await;
    assert!(
        cache
            .set_bytes_if_absent("reservation", b"third".to_vec(), Some(60))
            .await
    );
}

#[tokio::test]
async fn test_memory_cache_round_trips_json_and_ignores_invalid_json() {
    let cache = configured_cache(&cache_config("memory", 60)).await;

    assert_eq!(cache.backend_name(), "memory");
    cache.set("json", &vec!["alpha", "beta"], Some(60)).await;
    let stored = cache.get::<Vec<String>>("json").await.unwrap();
    assert_eq!(stored, vec!["alpha".to_string(), "beta".to_string()]);

    cache
        .set_bytes("json", b"not-json".to_vec(), Some(60))
        .await;
    assert_eq!(cache.get::<Vec<String>>("json").await, None);
}

#[tokio::test]
async fn test_memory_cache_delete_and_delete_many_remove_entries_and_reservations() {
    let cache = configured_cache(&cache_config("memory", 60)).await;

    cache.set_bytes("folder:1", b"one".to_vec(), Some(60)).await;
    cache.set_bytes("folder:2", b"two".to_vec(), Some(60)).await;
    cache
        .set_bytes("other:1", b"three".to_vec(), Some(60))
        .await;
    assert!(
        cache
            .set_bytes_if_absent("folder:reserved", b"reserved".to_vec(), Some(60))
            .await
    );

    cache
        .delete_many(&[
            "folder:1".to_string(),
            "folder:2".to_string(),
            "folder:reserved".to_string(),
        ])
        .await;

    assert_eq!(cache.get_bytes("folder:1").await, None);
    assert_eq!(cache.get_bytes("folder:2").await, None);
    assert_eq!(cache.get_bytes("other:1").await, Some(b"three".to_vec()));
    assert!(
        cache
            .set_bytes_if_absent("folder:reserved", b"new".to_vec(), Some(60))
            .await
    );

    cache.delete("other:1").await;
    assert_eq!(cache.get_bytes("other:1").await, None);
}

#[tokio::test]
async fn test_memory_cache_set_if_absent_is_atomic_for_concurrent_callers() {
    let cache = configured_cache(&cache_config("memory", 60)).await;
    let mut tasks = Vec::new();

    for i in 0..24 {
        let cache = cache.clone();
        tasks.push(tokio::spawn(async move {
            cache
                .set_bytes_if_absent("nonce", format!("value-{i}").into_bytes(), Some(60))
                .await
        }));
    }

    let inserted = futures::future::join_all(tasks)
        .await
        .into_iter()
        .map(|result| result.expect("cache reservation task should not panic"))
        .filter(|value| *value)
        .count();

    assert_eq!(inserted, 1);
    assert!(cache.get_bytes("nonce").await.is_some());
}

#[tokio::test]
async fn test_memory_cache_zero_ttl_entries_expire_immediately() {
    let cache = configured_cache(&cache_config("memory", 60)).await;

    cache.set_bytes("expired", b"value".to_vec(), Some(0)).await;
    assert_eq!(cache.get_bytes("expired").await, None);

    assert!(
        cache
            .set_bytes_if_absent("zero-reservation", b"first".to_vec(), Some(0))
            .await
    );
    assert_eq!(cache.get_bytes("zero-reservation").await, None);
    assert!(
        cache
            .set_bytes_if_absent("zero-reservation", b"second".to_vec(), Some(0))
            .await
    );
}

/// A Redis that refuses the credentials fails the same way on every start, so
/// `FallbackToMemory` returns the error instead of running on memory (#388).
#[cfg(feature = "redis")]
#[tokio::test]
async fn test_redis_backend_with_a_wrong_password_does_not_fall_back() {
    let container =
        aster_forge_test::redis::AuthenticatedRedisTestContainer::start("cache-right-password")
            .await;
    let Err(error) = create_cache(
        &CacheConfig {
            backend: "redis".to_string(),
            endpoint: CacheEndpoint::credentials(
                container.base_url(),
                None,
                Some("cache-wrong-password".to_owned()),
            ),
            default_ttl: 60,
        },
        CacheBackendFailurePolicy::FallbackToMemory,
        aster_forge_cache::CacheMetrics::disabled(),
    )
    .await
    else {
        panic!("a wrong password is a configuration error, not an outage");
    };
    assert!(!error.is_unavailable(), "{error:?}");
    assert!(
        matches!(
            &error,
            aster_forge_cache::CacheError::RedisClient(
                aster_forge_redis::RedisClientError::Connect(_)
            )
        ),
        "{error:?}"
    );
    assert!(!format!("{error} {error:?}").contains("cache-wrong-password"));
}

#[cfg(feature = "redis")]
#[tokio::test]
async fn test_redis_backend_with_invalid_url_can_return_the_construction_error() {
    let Err(error) = create_cache(
        &CacheConfig {
            backend: "redis".to_string(),
            endpoint: "not a redis url".into(),
            default_ttl: 60,
        },
        CacheBackendFailurePolicy::ReturnError,
        aster_forge_cache::CacheMetrics::disabled(),
    )
    .await
    else {
        panic!("explicit error policy should preserve Redis construction failure");
    };

    assert!(
        matches!(
            error,
            aster_forge_cache::CacheError::RedisClient(
                aster_forge_redis::RedisClientError::InvalidUrl(_)
            )
        ),
        "{error:?}"
    );
}

#[cfg(feature = "redis")]
#[tokio::test]
async fn test_redis_cache_round_trips_against_real_redis_container() {
    let container = RedisTestContainer::start(test_suite()).await;
    let cache = wait_for_redis_cache(container.url().to_string()).await;

    assert_eq!(cache.backend_name(), "redis");
    cache.health_check().await.unwrap();

    let json_key = unique_key("json");
    let bytes_key = unique_key("bytes");
    let nonce_key = unique_key("nonce");
    let prefix_base = unique_key("folder");

    cache.set(&json_key, &vec!["alpha", "beta"], Some(60)).await;
    assert_eq!(
        cache.get::<Vec<String>>(&json_key).await.unwrap(),
        vec!["alpha".to_string(), "beta".to_string()]
    );

    cache
        .set_bytes(&bytes_key, b"value".to_vec(), Some(60))
        .await;
    assert_eq!(cache.get_bytes(&bytes_key).await, Some(b"value".to_vec()));

    assert!(
        cache
            .set_bytes_if_absent(&nonce_key, b"first".to_vec(), Some(60))
            .await
    );
    assert!(
        !cache
            .set_bytes_if_absent(&nonce_key, b"second".to_vec(), Some(60))
            .await
    );
    assert_eq!(cache.get_bytes(&nonce_key).await, Some(b"first".to_vec()));

    let folders = aster_forge_cache::CacheGroup::new("folder").child(&prefix_base);
    let other_key = format!("{prefix_base}:other:1");
    for (leaf, value) in [("1", "one"), ("2", "two")] {
        let lookup = cache.lookup::<String>(&folders, leaf).await;
        assert_eq!(lookup.value, None);
        assert!(cache.fill(lookup.fill, &value, Some(60)).await);
    }
    cache
        .set_bytes(&other_key, b"three".to_vec(), Some(60))
        .await;
    assert_eq!(
        cache.lookup::<String>(&folders, "1").await.value.as_deref(),
        Some("one")
    );
    cache.invalidate_group(&folders).await;
    assert_eq!(cache.lookup::<String>(&folders, "1").await.value, None);
    assert_eq!(cache.lookup::<String>(&folders, "2").await.value, None);
    assert_eq!(cache.get_bytes(&other_key).await, Some(b"three".to_vec()));

    cache.delete(&other_key).await;
    assert_eq!(cache.get_bytes(&other_key).await, None);
}

mod increment_contract;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_memory_cache_satisfies_the_increment_contract() {
    increment_contract::run_all(
        "memory-increment",
        || async {
            let cache: std::sync::Arc<dyn aster_forge_cache::CacheBackend> =
                std::sync::Arc::new(aster_forge_cache::MemoryCache::new(
                    3_600,
                    aster_forge_cache::CacheMetrics::disabled(),
                ));
            cache
        },
        || async {
            let cache: std::sync::Arc<dyn aster_forge_cache::CacheBackend> = std::sync::Arc::new(
                aster_forge_cache::MemoryCache::new(1, aster_forge_cache::CacheMetrics::disabled()),
            );
            cache
        },
    )
    .await;
}

mod group_contract;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_memory_cache_satisfies_the_group_contract() {
    group_contract::run_all("memory-group", || async {
        let cache: std::sync::Arc<dyn aster_forge_cache::CacheBackend> = std::sync::Arc::new(
            aster_forge_cache::MemoryCache::new(3_600, aster_forge_cache::CacheMetrics::disabled()),
        );
        cache
    })
    .await;
}

#[cfg(feature = "redis")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_redis_cache_satisfies_the_group_contract() {
    let container = RedisTestContainer::start(test_suite()).await;
    let url = container.url().to_string();
    // The container keeps data across runs, and a PID can repeat: add a random run id.
    let prefix = format!("{}:{:016x}", unique_key("group"), rand::random::<u64>());
    group_contract::run_all(&prefix, || {
        let url = url.clone();
        async move { wait_for_redis_cache(url).await }
    })
    .await;
}

/// A forwarding wrapper keeps the group contract: every group call reaches the inner backend.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_a_forwarding_wrapper_satisfies_the_group_contract() {
    group_contract::run_all("forwarding-group", || async {
        let inner: std::sync::Arc<dyn aster_forge_cache::CacheBackend> = std::sync::Arc::new(
            aster_forge_cache::MemoryCache::new(3_600, aster_forge_cache::CacheMetrics::disabled()),
        );
        let cache: std::sync::Arc<dyn aster_forge_cache::CacheBackend> =
            std::sync::Arc::new(Forwarding(inner));
        cache
    })
    .await;
}

mod gcra_contract;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_memory_cache_satisfies_the_gcra_contract() {
    gcra_contract::run_all("memory-gcra", || async {
        let cache: std::sync::Arc<dyn aster_forge_cache::CacheBackend> = std::sync::Arc::new(
            aster_forge_cache::MemoryCache::new(3_600, aster_forge_cache::CacheMetrics::disabled()),
        );
        cache
    })
    .await;
}

/// A decorator that forwards every call: `check_gcra_support` and `gcra_acquire` have no default
/// implementation, so a wrapper must forward them, and then it satisfies the same contract.
struct Forwarding(std::sync::Arc<dyn aster_forge_cache::CacheBackend>);

#[async_trait::async_trait]
impl aster_forge_cache::CacheBackend for Forwarding {
    fn backend_name(&self) -> &'static str {
        self.0.backend_name()
    }
    fn scope(&self) -> aster_forge_cache::CacheScope {
        self.0.scope()
    }
    async fn health_check(&self) -> aster_forge_cache::Result<()> {
        self.0.health_check().await
    }
    async fn get_bytes(&self, key: &str) -> Option<Vec<u8>> {
        self.0.get_bytes(key).await
    }
    async fn take_bytes(&self, key: &str) -> Option<Vec<u8>> {
        self.0.take_bytes(key).await
    }
    async fn set_bytes(&self, key: &str, value: Vec<u8>, ttl_secs: Option<u64>) {
        self.0.set_bytes(key, value, ttl_secs).await;
    }
    async fn set_bytes_if_absent(&self, key: &str, value: Vec<u8>, ttl_secs: Option<u64>) -> bool {
        self.0.set_bytes_if_absent(key, value, ttl_secs).await
    }
    async fn increment(&self, key: &str, delta: u64, ttl_secs: Option<u64>) -> Option<u64> {
        self.0.increment(key, delta, ttl_secs).await
    }
    async fn check_gcra_support(
        &self,
        eviction: aster_forge_cache::RedisEvictionPolicy,
    ) -> Result<(), aster_forge_cache::GcraStartupError> {
        self.0.check_gcra_support(eviction).await
    }
    async fn gcra_acquire(
        &self,
        ready: &aster_forge_cache::GcraReady,
        key: &str,
        limit: aster_forge_cache::GcraLimit,
        clock: &dyn aster_forge_utils::time::TimeSource,
        fallback: aster_forge_cache::GcraFallback,
    ) -> Result<aster_forge_cache::GcraOutcome, aster_forge_cache::GcraError> {
        self.0
            .gcra_acquire(ready, key, limit, clock, fallback)
            .await
    }
    async fn delete(&self, key: &str) {
        self.0.delete(key).await;
    }
    async fn lookup_in_group(
        &self,
        group: &aster_forge_cache::CacheGroup,
        leaf: &str,
    ) -> aster_forge_cache::GroupLookup {
        self.0.lookup_in_group(group, leaf).await
    }
    async fn fill_in_group(
        &self,
        fill: aster_forge_cache::GroupFill,
        value: Vec<u8>,
        ttl_secs: Option<u64>,
    ) -> bool {
        self.0.fill_in_group(fill, value, ttl_secs).await
    }
    async fn delete_in_group(&self, group: &aster_forge_cache::CacheGroup, leaves: &[&str]) {
        self.0.delete_in_group(group, leaves).await;
    }
    async fn invalidate_group(&self, group: &aster_forge_cache::CacheGroup) {
        self.0.invalidate_group(group).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_a_forwarding_wrapper_satisfies_the_gcra_contract() {
    let inner: std::sync::Arc<dyn aster_forge_cache::CacheBackend> = std::sync::Arc::new(
        aster_forge_cache::MemoryCache::new(3_600, aster_forge_cache::CacheMetrics::disabled()),
    );
    gcra_contract::run_all("forwarding-gcra", || {
        let inner = std::sync::Arc::clone(&inner);
        async move {
            let cache: std::sync::Arc<dyn aster_forge_cache::CacheBackend> =
                std::sync::Arc::new(Forwarding(inner));
            cache
        }
    })
    .await;
}

/// A backend that stores nothing cannot decide atomically: its startup check says so, so no
/// limiter is ever built on it.
struct Noop;

#[async_trait::async_trait]
impl aster_forge_cache::CacheBackend for Noop {
    fn backend_name(&self) -> &'static str {
        "noop"
    }
    fn scope(&self) -> aster_forge_cache::CacheScope {
        aster_forge_cache::CacheScope::Process
    }
    async fn health_check(&self) -> aster_forge_cache::Result<()> {
        Ok(())
    }
    async fn get_bytes(&self, _key: &str) -> Option<Vec<u8>> {
        None
    }
    async fn take_bytes(&self, _key: &str) -> Option<Vec<u8>> {
        None
    }
    async fn set_bytes(&self, _key: &str, _value: Vec<u8>, _ttl_secs: Option<u64>) {}
    async fn set_bytes_if_absent(
        &self,
        _key: &str,
        _value: Vec<u8>,
        _ttl_secs: Option<u64>,
    ) -> bool {
        false
    }
    async fn increment(&self, _key: &str, _delta: u64, _ttl_secs: Option<u64>) -> Option<u64> {
        None
    }
    async fn check_gcra_support(
        &self,
        _eviction: aster_forge_cache::RedisEvictionPolicy,
    ) -> Result<(), aster_forge_cache::GcraStartupError> {
        Err(aster_forge_cache::GcraStartupError::Unsupported)
    }
    async fn gcra_acquire(
        &self,
        _ready: &aster_forge_cache::GcraReady,
        _key: &str,
        _limit: aster_forge_cache::GcraLimit,
        _clock: &dyn aster_forge_utils::time::TimeSource,
        _fallback: aster_forge_cache::GcraFallback,
    ) -> Result<aster_forge_cache::GcraOutcome, aster_forge_cache::GcraError> {
        Err(aster_forge_cache::GcraError::Unsupported)
    }
    async fn delete(&self, _key: &str) {}
    async fn lookup_in_group(
        &self,
        _group: &aster_forge_cache::CacheGroup,
        _leaf: &str,
    ) -> aster_forge_cache::GroupLookup {
        aster_forge_cache::GroupLookup::uncached()
    }
    async fn fill_in_group(
        &self,
        _fill: aster_forge_cache::GroupFill,
        _value: Vec<u8>,
        _ttl_secs: Option<u64>,
    ) -> bool {
        false
    }
    async fn delete_in_group(&self, _group: &aster_forge_cache::CacheGroup, _leaves: &[&str]) {}
    async fn invalidate_group(&self, _group: &aster_forge_cache::CacheGroup) {}
}

/// A backend that cannot run GCRA refuses to start a limiter under either eviction setting, and
/// a forwarding wrapper passes the refusal on instead of hiding it.
#[tokio::test]
async fn test_a_limiter_refuses_to_start_on_a_backend_without_gcra() {
    use aster_forge_cache::{GcraLimiter, GcraStartupError, RedisEvictionPolicy};
    let noop: std::sync::Arc<dyn aster_forge_cache::CacheBackend> = std::sync::Arc::new(Noop);
    let wrapped: std::sync::Arc<dyn aster_forge_cache::CacheBackend> =
        std::sync::Arc::new(Forwarding(std::sync::Arc::clone(&noop)));
    for cache in [noop, wrapped] {
        for eviction in [
            RedisEvictionPolicy::RequireNoEviction,
            RedisEvictionPolicy::AcceptEvictionRisk,
        ] {
            assert!(matches!(
                GcraLimiter::new(
                    std::sync::Arc::clone(&cache),
                    eviction,
                    std::sync::Arc::new(aster_forge_utils::time::SystemClock)
                )
                .await
                .err(),
                Some(GcraStartupError::Unsupported)
            ));
        }
    }
}

/// The memory backend has nothing to check: a limiter starts under either eviction setting, and
/// limits from configuration and from code decide the same.
#[tokio::test]
async fn test_a_limiter_starts_on_memory_and_takes_configured_limits() {
    use aster_forge_cache::{
        GcraDecision, GcraFallback, GcraLimit, GcraLimitConfig, GcraLimiter, RedisEvictionPolicy,
    };
    use std::num::{NonZeroU32, NonZeroU64};
    let configured =
        GcraLimitConfig::new(NonZeroU64::new(60).unwrap(), NonZeroU32::new(2).unwrap()).unwrap();
    let coded = GcraLimit::new(
        std::time::Duration::from_mins(1),
        NonZeroU32::new(2).unwrap(),
    )
    .unwrap();
    assert_eq!(GcraLimit::from(configured), coded);
    for eviction in [
        RedisEvictionPolicy::RequireNoEviction,
        RedisEvictionPolicy::AcceptEvictionRisk,
    ] {
        let cache: std::sync::Arc<dyn aster_forge_cache::CacheBackend> = std::sync::Arc::new(
            aster_forge_cache::MemoryCache::new(3_600, aster_forge_cache::CacheMetrics::disabled()),
        );
        let limiter = GcraLimiter::new(
            cache,
            eviction,
            std::sync::Arc::new(aster_forge_utils::time::SystemClock),
        )
        .await
        .unwrap();
        let decide = async |limit: GcraLimit| {
            limiter
                .acquire("bucket", limit, GcraFallback::Refuse)
                .await
                .unwrap()
                .decision()
        };
        assert_eq!(
            limiter
                .acquire("bucket", configured, GcraFallback::Refuse)
                .await
                .unwrap()
                .decision(),
            GcraDecision::Allowed { remaining: 1 }
        );
        assert_eq!(decide(coded).await, GcraDecision::Allowed { remaining: 0 });
        assert!(matches!(decide(coded).await, GcraDecision::Limited { .. }));
    }
}

/// The scope is the constructed backend's: memory is per process, a wrapper forwards it, and a
/// limiter reports the scope and name of the cache it was built on.
#[tokio::test]
async fn test_the_scope_is_the_constructed_backends() {
    use aster_forge_cache::{CacheScope, GcraLimiter, RedisEvictionPolicy};
    let memory: std::sync::Arc<dyn aster_forge_cache::CacheBackend> = std::sync::Arc::new(
        aster_forge_cache::MemoryCache::new(60, aster_forge_cache::CacheMetrics::disabled()),
    );
    assert_eq!(memory.scope(), CacheScope::Process);
    let wrapped: std::sync::Arc<dyn aster_forge_cache::CacheBackend> =
        std::sync::Arc::new(Forwarding(std::sync::Arc::clone(&memory)));
    assert_eq!(wrapped.scope(), CacheScope::Process);
    let limiter = GcraLimiter::new(
        wrapped,
        RedisEvictionPolicy::RequireNoEviction,
        std::sync::Arc::new(aster_forge_utils::time::SystemClock),
    )
    .await
    .unwrap();
    assert_eq!(limiter.scope(), CacheScope::Process);
    assert_eq!(limiter.backend_name(), "memory");
    assert_eq!(CacheScope::Process.as_str(), "process");
    assert_eq!(CacheScope::Shared.as_str(), "shared");
}

/// A Redis configuration whose Redis is unreachable at startup still builds the Redis cache, on
/// its local fallback (#614): the scope is the backend's, shared, and the limiter's checks wait
/// for Redis; until then each acquisition says it was decided by the local fallback.
#[cfg(feature = "redis")]
#[tokio::test]
async fn test_a_startup_fallback_keeps_the_redis_scope_and_decides_locally() {
    use aster_forge_cache::{
        CacheScope, GcraFallback, GcraLimiter, GcraSource, RedisEvictionPolicy,
    };
    let cache = aster_forge_cache::create_cache(
        &CacheConfig {
            backend: "redis".to_string(),
            endpoint: "redis://127.0.0.1:1".into(),
            default_ttl: 60,
        },
        aster_forge_cache::CacheBackendFailurePolicy::FallbackToMemory,
        aster_forge_cache::CacheMetrics::disabled(),
    )
    .await
    .unwrap();
    assert_eq!(cache.backend_name(), "redis");
    assert_eq!(cache.scope(), CacheScope::Shared);
    let limiter = GcraLimiter::new(
        cache,
        RedisEvictionPolicy::RequireNoEviction,
        std::sync::Arc::new(aster_forge_utils::time::SystemClock),
    )
    .await
    .unwrap();
    assert_eq!(limiter.scope(), CacheScope::Shared);
    let limit = aster_forge_cache::GcraLimit::new(
        std::time::Duration::from_secs(1),
        std::num::NonZeroU32::new(1).unwrap(),
    )
    .unwrap();
    let outcome = limiter
        .acquire("startup", limit, GcraFallback::Local)
        .await
        .unwrap();
    assert_eq!(outcome.source(), GcraSource::LocalFallback);
}

/// Backends outside the crate can build outcomes.
#[test]
fn test_outcomes_can_be_built_outside_the_crate() {
    use aster_forge_cache::{GcraDecision, GcraOutcome, GcraSource};
    let local = GcraOutcome::new(
        GcraDecision::Allowed { remaining: 1 },
        GcraSource::LocalFallback,
    );
    assert!(local.is_allowed());
    assert_eq!(local.source(), GcraSource::LocalFallback);
}
