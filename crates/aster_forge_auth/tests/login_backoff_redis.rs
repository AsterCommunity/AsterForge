//! Login failure backoff against a real Redis (requires Docker): the same contract as the memory
//! cache, including concurrent failures racing on Redis `SET NX`.

mod login_backoff_support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use aster_forge_cache::{CacheBackend, RedisCache};
use aster_forge_test::{redis::RedisTestContainer, suite::TestContainerSuite};

fn test_suite() -> &'static TestContainerSuite {
    static SUITE: OnceLock<TestContainerSuite> = OnceLock::new();
    SUITE.get_or_init(|| TestContainerSuite::new("asterforge-auth"))
}

/// The shared container keeps data across runs, so namespaces are unique per test process.
fn unique_namespace() -> String {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    format!(
        "asterforge-auth-it:{}:{}:{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn redis_cache_satisfies_the_backoff_contract() {
    let container = RedisTestContainer::start(test_suite()).await;
    let url = container.url().to_string();
    login_backoff_support::run_all(&unique_namespace(), || {
        let url = url.clone();
        async move {
            let cache: Arc<dyn CacheBackend> = Arc::new(
                RedisCache::new(
                    &url,
                    60,
                    aster_forge_cache::CacheMetrics::disabled(),
                    aster_forge_cache::GcraEvictionPolicy::RequireNoEviction,
                )
                .await
                .expect("Redis cache should connect to the test container"),
            );
            cache
        }
    })
    .await;
}
