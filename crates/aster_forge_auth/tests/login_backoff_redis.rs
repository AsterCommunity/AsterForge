//! Login failure backoff against a real Redis (requires Docker): the same contract as the memory
//! cache, including concurrent failures racing on Redis `SET NX`.

mod login_backoff_support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use aster_forge_cache::CacheBackend;
use aster_forge_test::{redis::RedisTestContainer, suite::TestContainerSuite};

/// The Redis cache [`create_cache`](aster_forge_cache::create_cache) builds for `url`: the one
/// constructor (#614).
async fn connect_redis(
    url: &str,
    default_ttl: u64,
) -> Result<std::sync::Arc<dyn aster_forge_cache::CacheBackend>, aster_forge_cache::CacheError> {
    aster_forge_cache::create_cache(
        &aster_forge_cache::CacheConfig {
            backend: "redis".to_owned(),
            endpoint: url.into(),
            default_ttl,
        },
        aster_forge_cache::CacheBackendFailurePolicy::ReturnError,
        aster_forge_cache::CacheMetrics::disabled(),
    )
    .await
}

fn test_suite() -> &'static TestContainerSuite {
    static SUITE: OnceLock<TestContainerSuite> = OnceLock::new();
    SUITE.get_or_init(|| TestContainerSuite::new("asterforge-auth"))
}

/// The shared container keeps data across runs, so namespaces are unique per test process.
fn unique_namespace() -> aster_forge_utils::reverse_dns::ReverseDns {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    aster_forge_utils::reverse_dns::ReverseDns::parse(&format!(
        "com.example.it.p{}.u{}.c{}",
        std::process::id(),
        aster_forge_utils::id::new_uuid().replace('-', ""),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    ))
    .expect("a namespace")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn redis_cache_satisfies_the_backoff_contract() {
    let container = RedisTestContainer::start(test_suite()).await;
    let url = container.url().to_string();
    login_backoff_support::run_all(&unique_namespace(), || {
        let url = url.clone();
        async move {
            let cache: Arc<dyn CacheBackend> = connect_redis(&url, 60)
                .await
                .expect("Redis cache should connect to the test container");
            cache
        }
    })
    .await;
}
