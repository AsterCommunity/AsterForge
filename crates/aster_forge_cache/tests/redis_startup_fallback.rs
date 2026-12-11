//! A Redis that is down when the process starts, under `FallbackToMemory` (#614): the cache
//! starts on its local fallback, and a Redis that comes up later is picked up without a restart.
//! A real Redis behind a local forwarder that closes every connection until after construction
//! stands in for "Redis comes back".

#![expect(
    clippy::arithmetic_side_effects,
    clippy::let_underscore_must_use,
    reason = "test code: a panic fails the test"
)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use aster_forge_cache::{
    CacheBackend, CacheBackendFailurePolicy, CacheConfig, CacheError, CacheMetrics, GcraFallback,
    GcraLimiter, GcraSource, GcraStartupError, RedisEvictionPolicy, create_cache,
};
use aster_forge_test::redis::AuthenticatedRedisTestContainer;
use aster_forge_utils::time::SystemClock;
use aster_forge_utils::url::CredentialedUrl;

const PASSWORD: &str = "startup-fallback";

/// A stand-in for a Redis that is down and later comes back: a loopback listener that holds its
/// port for the whole test (no release-and-rebind race) and closes every connection until
/// [`Self::bring_up`], then forwards to the real Redis.
struct Forwarder {
    port: u16,
    up: Arc<AtomicBool>,
}

impl Forwarder {
    /// Binds the port and starts refusing; `target` is the real Redis (`host:port`).
    async fn start(target: String) -> Self {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind a loopback port");
        let port = listener.local_addr().expect("address").port();
        let up = Arc::new(AtomicBool::new(false));
        let accepting = Arc::clone(&up);
        tokio::spawn(async move {
            while let Ok((mut inbound, _)) = listener.accept().await {
                if !accepting.load(Ordering::SeqCst) {
                    // Redis is down: the connection closes before any reply.
                    drop(inbound);
                    continue;
                }
                let target = target.clone();
                tokio::spawn(async move {
                    if let Ok(mut outbound) = tokio::net::TcpStream::connect(target).await {
                        let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
                    }
                });
            }
        });
        Self { port, up }
    }

    /// Redis "comes back": new connections reach it.
    fn bring_up(&self) {
        self.up.store(true, Ordering::SeqCst);
    }
}

/// `host:port` of a `redis://host:port/db` URL.
fn authority(url: &str) -> String {
    let rest = url.strip_prefix("redis://").expect("a redis:// URL");
    rest.split('/').next().expect("an authority").to_owned()
}

/// A cache built while nothing listens on `port`, and a limiter whose checks were deferred.
async fn started_without_redis(port: u16) -> (Arc<dyn CacheBackend>, GcraLimiter) {
    let config = CacheConfig {
        backend: "redis".to_owned(),
        endpoint: CredentialedUrl::Credentials {
            base_url: format!("redis://127.0.0.1:{port}/0"),
            username: None,
            password: Some(PASSWORD.to_owned()),
        },
        default_ttl: 60,
    };
    let cache = create_cache(
        &config,
        CacheBackendFailurePolicy::FallbackToMemory,
        CacheMetrics::disabled(),
    )
    .await
    .expect("an unreachable Redis starts the cache on its fallback");
    assert!(matches!(
        cache.health_check().await,
        Err(CacheError::RedisFallbackMode { .. })
    ));
    let limiter = GcraLimiter::new(
        Arc::clone(&cache),
        RedisEvictionPolicy::RequireNoEviction,
        Arc::new(SystemClock),
    )
    .await
    .expect("the checks wait for Redis");
    (cache, limiter)
}

async fn acquire(limiter: &GcraLimiter, key: &str) -> GcraSource {
    let limit = aster_forge_cache::GcraLimit::new(
        Duration::from_secs(1),
        std::num::NonZeroU32::new(100).expect("non-zero"),
    )
    .expect("a valid limit");
    limiter
        .acquire(key, limit, GcraFallback::Local)
        .await
        .expect("a decision")
        .source()
}

/// Polls the health check until it stops reporting the outage; the circuit probes Redis every
/// cooldown (5 s), and the first probe after the forwarder starts may still see the failed
/// reconnect, so this allows a few cooldowns.
async fn until_redis_answers(cache: &dyn CacheBackend) -> aster_forge_cache::Result<()> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        match cache.health_check().await {
            Err(error) if error.is_unavailable() && tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            result => return result,
        }
    }
}

/// Redis comes up after startup: the same cache and limiter use it, no restart. Values written
/// through the cache land in Redis, and GCRA is decided by Redis.
#[tokio::test]
async fn a_redis_that_comes_up_after_startup_is_used_without_a_restart() {
    let container = AuthenticatedRedisTestContainer::start(PASSWORD).await;
    let redis = Forwarder::start(authority(container.base_url())).await;
    let (cache, limiter) = started_without_redis(redis.port).await;
    assert_eq!(
        acquire(&limiter, "startup-fallback:before").await,
        GcraSource::LocalFallback
    );

    redis.bring_up();
    until_redis_answers(cache.as_ref())
        .await
        .expect("Redis answers through the forwarder");

    assert_eq!(
        acquire(&limiter, "startup-fallback:after").await,
        GcraSource::Backend
    );
    cache
        .set_bytes("startup-fallback:key", b"in-redis".to_vec(), Some(60))
        .await;
    let url = aster_forge_utils::url::url_with_credentials(
        container.base_url(),
        None,
        Some(PASSWORD),
        "test Redis",
    )
    .expect("credential URL");
    let mut direct = redis::Client::open(url)
        .expect("client")
        .get_multiplexed_async_connection()
        .await
        .expect("direct connection");
    let stored: Option<Vec<u8>> = redis::cmd("GET")
        .arg("startup-fallback:key")
        .query_async(&mut direct)
        .await
        .expect("GET");
    assert_eq!(stored.as_deref(), Some(&b"in-redis"[..]));
}

/// Redis comes up after startup but may evict keys: the cache uses it, GCRA stays on its
/// fallback and the health check is degraded with the reason.
#[tokio::test]
async fn a_redis_that_comes_up_unfit_keeps_gcra_on_its_fallback() {
    let container = AuthenticatedRedisTestContainer::start(PASSWORD).await;
    let url = aster_forge_utils::url::url_with_credentials(
        container.base_url(),
        None,
        Some(PASSWORD),
        "test Redis",
    )
    .expect("credential URL");
    let mut admin = redis::Client::open(url)
        .expect("client")
        .get_multiplexed_async_connection()
        .await
        .expect("admin connection");
    for (key, value) in [("maxmemory", "64mb"), ("maxmemory-policy", "allkeys-lru")] {
        let () = redis::cmd("CONFIG")
            .arg("SET")
            .arg(key)
            .arg(value)
            .query_async(&mut admin)
            .await
            .expect("CONFIG SET on the test's own Redis");
    }
    let redis = Forwarder::start(authority(container.base_url())).await;
    let (cache, limiter) = started_without_redis(redis.port).await;

    redis.bring_up();
    let health = until_redis_answers(cache.as_ref()).await;
    let Err(CacheError::GcraChecksFailed(GcraStartupError::RedisEvictionUnsafe { policy, .. })) =
        health
    else {
        panic!("the checks fail on an evicting Redis: {health:?}");
    };
    assert_eq!(policy, "allkeys-lru");
    assert_eq!(
        acquire(&limiter, "startup-fallback:unfit").await,
        GcraSource::LocalFallback
    );
    // The cache itself uses Redis.
    cache
        .set_bytes("startup-fallback:unfit-key", b"in-redis".to_vec(), Some(60))
        .await;
    let stored: Option<Vec<u8>> = redis::cmd("GET")
        .arg("startup-fallback:unfit-key")
        .query_async(&mut admin)
        .await
        .expect("GET");
    assert_eq!(stored.as_deref(), Some(&b"in-redis"[..]));
}
