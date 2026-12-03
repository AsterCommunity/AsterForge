//! Integration coverage for cache backend construction and runtime semantics.
//!
//! These tests exercise the public factory and trait-object API instead of private implementation
//! details. The Redis test uses a real container so fallback behavior and wire-level round trips
//! stay aligned with production dependencies.

#[cfg(feature = "redis")]
use aster_forge_cache::{CacheBackendFailurePolicy, create_cache_with_policy};
use aster_forge_cache::{CacheConfig, CacheEndpoint, CacheExt, create_cache};
#[cfg(feature = "redis")]
use aster_forge_test::{redis::RedisTestContainer, suite::TestContainerSuite};
#[cfg(feature = "redis")]
use std::sync::Arc;
#[cfg(feature = "redis")]
use tokio::time::{Duration, Instant, sleep};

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
        let cache = create_cache(
            &config,
            aster_forge_cache::CacheMetrics::disabled(),
            aster_forge_cache::GcraEvictionPolicy::RequireNoEviction,
        )
        .await
        .expect("cache construction");
        if cache.backend_name() == "redis" {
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
    let cache = create_cache(
        &cache_config("memory", 60),
        aster_forge_cache::CacheMetrics::disabled(),
        aster_forge_cache::GcraEvictionPolicy::RequireNoEviction,
    )
    .await
    .expect("cache construction");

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
    let cache = create_cache(
        &cache_config("memory", 60),
        aster_forge_cache::CacheMetrics::disabled(),
        aster_forge_cache::GcraEvictionPolicy::RequireNoEviction,
    )
    .await
    .expect("cache construction");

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
async fn test_memory_cache_delete_and_invalidate_prefix_remove_entries_and_reservations() {
    let cache = create_cache(
        &cache_config("unknown-backend", 60),
        aster_forge_cache::CacheMetrics::disabled(),
        aster_forge_cache::GcraEvictionPolicy::RequireNoEviction,
    )
    .await
    .expect("cache construction");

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

    cache.invalidate_prefix("folder:").await;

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
    let cache = create_cache(
        &cache_config("memory", 60),
        aster_forge_cache::CacheMetrics::disabled(),
        aster_forge_cache::GcraEvictionPolicy::RequireNoEviction,
    )
    .await
    .expect("cache construction");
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
    let cache = create_cache(
        &cache_config("memory", 60),
        aster_forge_cache::CacheMetrics::disabled(),
        aster_forge_cache::GcraEvictionPolicy::RequireNoEviction,
    )
    .await
    .expect("cache construction");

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

#[cfg(feature = "redis")]
#[tokio::test]
async fn test_redis_backend_with_invalid_url_falls_back_to_memory() {
    let cache = create_cache(
        &CacheConfig {
            backend: "redis".to_string(),
            endpoint: "not a redis url".into(),
            default_ttl: 60,
        },
        aster_forge_cache::CacheMetrics::disabled(),
        aster_forge_cache::GcraEvictionPolicy::RequireNoEviction,
    )
    .await
    .expect("cache construction");

    assert_eq!(cache.backend_name(), "memory");
    cache
        .set_bytes("fallback", b"value".to_vec(), Some(60))
        .await;
    assert_eq!(cache.get_bytes("fallback").await, Some(b"value".to_vec()));
}

#[cfg(feature = "redis")]
#[tokio::test]
async fn test_redis_backend_with_invalid_url_can_return_the_construction_error() {
    let Err(error) = create_cache_with_policy(
        &CacheConfig {
            backend: "redis".to_string(),
            endpoint: "not a redis url".into(),
            default_ttl: 60,
        },
        CacheBackendFailurePolicy::ReturnError,
        aster_forge_cache::CacheMetrics::disabled(),
        aster_forge_cache::GcraEvictionPolicy::RequireNoEviction,
    )
    .await
    else {
        panic!("explicit error policy should preserve Redis construction failure");
    };

    assert!(error.to_string().contains("redis cache connection"));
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

    let folder_prefix = format!("{prefix_base}:folder:");
    let other_key = format!("{prefix_base}:other:1");
    cache
        .set_bytes(&format!("{folder_prefix}1"), b"one".to_vec(), Some(60))
        .await;
    cache
        .set_bytes(&format!("{folder_prefix}2"), b"two".to_vec(), Some(60))
        .await;
    cache
        .set_bytes(&other_key, b"three".to_vec(), Some(60))
        .await;
    cache.invalidate_prefix(&folder_prefix).await;
    assert_eq!(cache.get_bytes(&format!("{folder_prefix}1")).await, None);
    assert_eq!(cache.get_bytes(&format!("{folder_prefix}2")).await, None);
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

/// A decorator that forwards every call: `gcra_acquire` has no default implementation, so a
/// wrapper must forward it, and then it satisfies the same contract.
struct Forwarding(std::sync::Arc<dyn aster_forge_cache::CacheBackend>);

#[async_trait::async_trait]
impl aster_forge_cache::CacheBackend for Forwarding {
    fn backend_name(&self) -> &'static str {
        self.0.backend_name()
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
    async fn gcra_acquire(
        &self,
        key: &str,
        limit: aster_forge_cache::GcraLimit,
        clock: &dyn aster_forge_cache::GcraClock,
        fallback: aster_forge_cache::GcraFallback,
    ) -> Result<aster_forge_cache::GcraOutcome, aster_forge_cache::GcraError> {
        self.0.gcra_acquire(key, limit, clock, fallback).await
    }
    async fn delete(&self, key: &str) {
        self.0.delete(key).await;
    }
    async fn invalidate_prefix(&self, prefix: &str) {
        self.0.invalidate_prefix(prefix).await;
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

/// A backend that stores nothing cannot decide atomically: `Unsupported`, never an admission.
struct Noop;

#[async_trait::async_trait]
impl aster_forge_cache::CacheBackend for Noop {
    fn backend_name(&self) -> &'static str {
        "noop"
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
    async fn gcra_acquire(
        &self,
        _key: &str,
        _limit: aster_forge_cache::GcraLimit,
        _clock: &dyn aster_forge_cache::GcraClock,
        _fallback: aster_forge_cache::GcraFallback,
    ) -> Result<aster_forge_cache::GcraOutcome, aster_forge_cache::GcraError> {
        Err(aster_forge_cache::GcraError::Unsupported)
    }
    async fn delete(&self, _key: &str) {}
    async fn invalidate_prefix(&self, _prefix: &str) {}
}

#[tokio::test]
async fn test_a_noop_backend_never_decides_a_gcra_acquisition() {
    let cache: std::sync::Arc<dyn aster_forge_cache::CacheBackend> = std::sync::Arc::new(Noop);
    let limit = aster_forge_cache::GcraLimit::new(
        std::time::Duration::from_secs(1),
        std::num::NonZeroU32::new(1).unwrap(),
    )
    .unwrap();
    for fallback in [
        aster_forge_cache::GcraFallback::Local,
        aster_forge_cache::GcraFallback::Refuse,
    ] {
        assert_eq!(
            cache
                .gcra_acquire("key", limit, &aster_forge_cache::SystemGcraClock, fallback)
                .await,
            Err(aster_forge_cache::GcraError::Unsupported)
        );
    }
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
