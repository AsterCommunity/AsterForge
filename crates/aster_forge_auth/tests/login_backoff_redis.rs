//! Login failure backoff against a real Redis (requires Docker): the same contract as the memory
//! cache, including concurrent failures racing on Redis `SET NX`.

mod login_backoff_support;

use std::sync::Arc;

use aster_forge_cache::{CacheBackend, RedisCache};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn redis_cache_satisfies_the_backoff_contract() {
    let namespace = aster_forge_test::redis().await.namespace();
    let url = namespace.url().to_string();
    login_backoff_support::run_all(namespace.name(), || {
        let url = url.clone();
        async move {
            let cache: Arc<dyn CacheBackend> = Arc::new(
                RedisCache::new(&url, 60)
                    .await
                    .expect("Redis cache should connect to the test container"),
            );
            cache
        }
    })
    .await;
}
