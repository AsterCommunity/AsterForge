//! Login failure backoff on the in-process memory cache, plus the modes that never block.

mod login_backoff_support;

use std::sync::Arc;

use aster_forge_auth::credentials::{
    LoginBackoff, LoginBackoffDecision, LoginBackoffKey, LoginBackoffPolicy,
};
use aster_forge_cache::{CacheBackend, MemoryCache};
use login_backoff_support::clock_at;

fn memory_cache() -> Arc<dyn CacheBackend> {
    Arc::new(MemoryCache::new(
        60,
        aster_forge_cache::CacheMetrics::disabled(),
    ))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn memory_cache_satisfies_the_backoff_contract() {
    login_backoff_support::run_all(
        &aster_forge_utils::reverse_dns::ReverseDns::new("com.example.memory"),
        || async { memory_cache() },
    )
    .await;
}

#[tokio::test]
async fn disabled_backoff_always_allows() {
    let guard = LoginBackoff::disabled();
    assert!(!guard.is_enabled());
    let alice = LoginBackoffKey::new(
        &login_backoff_support::support_id("alice"),
        "198.51.100.7".parse().unwrap(),
    );
    for _ in 0..20 {
        assert_eq!(
            guard.record_failure(&alice).await,
            LoginBackoffDecision::Allowed
        );
    }
    assert_eq!(guard.check(&alice).await, LoginBackoffDecision::Allowed);
    guard.record_success(&alice).await;
    assert!(
        LoginBackoff::new(
            memory_cache(),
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
            aster_forge_utils::reverse_dns::ReverseDns::new("com.example.test.login"),
            LoginBackoffPolicy::default(),
            std::sync::Arc::new(aster_forge_utils::time::SystemClock)
        )
        .is_enabled()
    );
}

/// A cache that stores nothing, like a product's no-op backend: it cannot count (`increment`
/// returns `None`) and reads find nothing. Whatever its set-if-absent answers, nothing is counted.
struct NoopCache {
    claims: bool,
}

#[async_trait::async_trait]
impl CacheBackend for NoopCache {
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
    ) -> aster_forge_cache::SetIfAbsent {
        if self.claims {
            aster_forge_cache::SetIfAbsent::Claimed
        } else {
            aster_forge_cache::SetIfAbsent::NotClaimed
        }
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
    ) -> aster_forge_cache::FillOutcome {
        aster_forge_cache::FillOutcome::NotStored
    }
    async fn delete_in_group(&self, _group: &aster_forge_cache::CacheGroup, _leaves: &[&str]) {}
    async fn invalidate_group(&self, _group: &aster_forge_cache::CacheGroup) {}
}

#[tokio::test]
async fn noop_cache_always_allows() {
    for claims in [true, false] {
        let guard = LoginBackoff::new(
            Arc::new(NoopCache { claims }),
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
            aster_forge_utils::reverse_dns::ReverseDns::new("com.example.test.login"),
            LoginBackoffPolicy::default(),
            Arc::new(clock_at(1_800_000_000)),
        );
        let alice = LoginBackoffKey::new(
            &login_backoff_support::support_id("alice"),
            "198.51.100.7".parse().unwrap(),
        );
        for _ in 0..20 {
            assert_eq!(
                guard.record_failure(&alice).await,
                LoginBackoffDecision::Allowed,
                "claims={claims}"
            );
        }
        assert_eq!(guard.check(&alice).await, LoginBackoffDecision::Allowed);
    }
}
