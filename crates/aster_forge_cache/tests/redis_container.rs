//! Integration tests for Redis backend edge semantics against a real server.
//!
//! These tests pin the zero-TTL contract and the circuit-breaker error classification that the
//! fake-driver unit tests cover mechanically: a real Redis rejects `SETEX 0`, and a real
//! `WRONGTYPE` reply is a command error that must not degrade the backend.

use aster_forge_cache::{CacheBackend, RedisCache};
use aster_forge_test::{
    redis::{AuthenticatedRedisTestContainer, RedisTestContainer},
    suite::TestContainerSuite,
};
use redis::AsyncCommands;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{OnceLock, atomic};

fn test_suite() -> &'static TestContainerSuite {
    static SUITE: OnceLock<TestContainerSuite> = OnceLock::new();
    SUITE.get_or_init(|| TestContainerSuite::new("asterforge-cache"))
}

/// The shared container keeps data across runs, so keys must be unique per test process.
fn unique_key(name: &str) -> String {
    static COUNTER: atomic::AtomicUsize = AtomicUsize::new(0);
    format!(
        "asterforge-cache-it:{}:{}:{name}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    )
}

async fn redis_cache() -> (RedisTestContainer, RedisCache) {
    let container = RedisTestContainer::start(test_suite()).await;
    let cache = RedisCache::new(container.url(), 60)
        .await
        .expect("Redis cache should connect to the test container");
    (container, cache)
}

#[tokio::test]
async fn raw_reserved_password_connects_and_round_trips_cache_data() {
    let password = "cache#[]{}^+=*@:/?%Special";
    let container = AuthenticatedRedisTestContainer::start(password).await;
    let cache = RedisCache::from_credentials(container.base_url(), None, Some(password), 60)
        .await
        .expect("raw Redis password should be encoded by Forge");
    let key = unique_key("credentialed");

    cache
        .set_bytes(&key, b"credentialed-value".to_vec(), Some(60))
        .await;
    assert_eq!(
        cache.get_bytes(&key).await,
        Some(b"credentialed-value".to_vec())
    );
    cache.delete(&key).await;

    let wrong_password = "wrong#cache-secret";
    let result =
        RedisCache::from_credentials(container.base_url(), None, Some(wrong_password), 60).await;
    let Err(error) = result else {
        panic!("wrong Redis password should fail cache initialization");
    };
    let message = error.to_string();
    assert!(!message.contains(wrong_password));
    assert!(!message.contains("wrong%23cache-secret"));
}

#[tokio::test]
async fn zero_ttl_set_expires_immediately_and_keeps_backend_healthy() {
    let (_container, cache) = redis_cache().await;
    let key = unique_key("zero-set");

    cache.set_bytes(&key, b"v1".to_vec(), Some(60)).await;
    assert_eq!(cache.get_bytes(&key).await, Some(b"v1".to_vec()));

    cache.set_bytes(&key, b"v2".to_vec(), Some(0)).await;
    assert_eq!(cache.get_bytes(&key).await, None);

    cache
        .health_check()
        .await
        .expect("a zero-TTL write must not degrade the backend");
    cache.set_bytes(&key, b"v3".to_vec(), Some(60)).await;
    assert_eq!(cache.get_bytes(&key).await, Some(b"v3".to_vec()));

    cache.delete(&key).await;
}

#[tokio::test]
async fn zero_ttl_set_if_absent_reports_absence_without_retaining() {
    let (_container, cache) = redis_cache().await;
    let key = unique_key("zero-nx");

    assert!(
        cache
            .set_bytes_if_absent(&key, b"v".to_vec(), Some(0))
            .await
    );
    assert_eq!(cache.get_bytes(&key).await, None);
    assert!(
        cache
            .set_bytes_if_absent(&key, b"v2".to_vec(), Some(0))
            .await,
        "nothing is retained, so a second zero-TTL insert also succeeds"
    );

    cache.set_bytes(&key, b"live".to_vec(), Some(60)).await;
    assert!(
        !cache
            .set_bytes_if_absent(&key, b"v".to_vec(), Some(0))
            .await,
        "an existing live value rejects the insert"
    );
    assert_eq!(cache.get_bytes(&key).await, Some(b"live".to_vec()));

    cache.delete(&key).await;
}

#[tokio::test]
async fn wrongtype_reply_is_a_single_operation_error_not_an_outage() {
    let (container, cache) = redis_cache().await;
    let list_key = unique_key("wrongtype");
    let data_key = unique_key("wrongtype-data");

    let client = redis::Client::open(container.url()).expect("redis client should open");
    let mut conn = client
        .get_multiplexed_async_connection()
        .await
        .expect("redis connection should establish");
    conn.rpush::<_, _, ()>(&list_key, "item")
        .await
        .expect("seed a list key");

    // GET on a list key answers WRONGTYPE: the read reports a miss...
    assert_eq!(cache.get_bytes(&list_key).await, None);
    // ...and the backend keeps asking Redis instead of hiding behind the fallback.
    assert_eq!(cache.get_bytes(&list_key).await, None);

    cache
        .health_check()
        .await
        .expect("WRONGTYPE must not open the fallback circuit");
    cache
        .set_bytes(&data_key, b"value".to_vec(), Some(60))
        .await;
    assert_eq!(cache.get_bytes(&data_key).await, Some(b"value".to_vec()));

    cache.delete(&data_key).await;
    conn.del::<_, ()>(&list_key)
        .await
        .expect("clean up list key");
}

#[tokio::test]
async fn one_second_ttl_expires_on_the_server() {
    let (_container, cache) = redis_cache().await;
    let key = unique_key("ttl-boundary");

    cache.set_bytes(&key, b"short".to_vec(), Some(1)).await;
    assert_eq!(cache.get_bytes(&key).await, Some(b"short".to_vec()));

    tokio::time::sleep(std::time::Duration::from_millis(1_200)).await;
    assert_eq!(cache.get_bytes(&key).await, None);
}

#[tokio::test]
async fn invalidate_prefix_treats_glob_metacharacters_as_literal() {
    let (_container, cache) = redis_cache().await;
    let base = unique_key("glob");
    // `[ab]` is a glob character class: unescaped, the pattern would also match the
    // decoy keys and delete them while the literal-bracket target survives.
    let prefix = format!("{base}:[ab]");
    let target = format!("{prefix}:target");
    let decoy_a = format!("{base}:a:decoy");
    let decoy_b = format!("{base}:b:decoy");

    for key in [&target, &decoy_a, &decoy_b] {
        cache.set_bytes(key, b"value".to_vec(), Some(60)).await;
    }

    cache.invalidate_prefix(&prefix).await;

    assert_eq!(cache.get_bytes(&target).await, None);
    assert_eq!(cache.get_bytes(&decoy_a).await, Some(b"value".to_vec()));
    assert_eq!(cache.get_bytes(&decoy_b).await, Some(b"value".to_vec()));

    cache.delete(&decoy_a).await;
    cache.delete(&decoy_b).await;
}

mod increment_contract;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn redis_cache_satisfies_the_increment_contract() {
    let container = RedisTestContainer::start(test_suite()).await;
    let url = container.url().to_string();
    let default_ttl_url = url.clone();
    increment_contract::run_all(
        &unique_key("increment"),
        || {
            let url = url.clone();
            async move {
                let cache: std::sync::Arc<dyn CacheBackend> = std::sync::Arc::new(
                    RedisCache::new(&url, 3_600)
                        .await
                        .expect("Redis cache should connect to the test container"),
                );
                cache
            }
        },
        || async move {
            let cache: std::sync::Arc<dyn CacheBackend> = std::sync::Arc::new(
                RedisCache::new(&default_ttl_url, 1)
                    .await
                    .expect("Redis cache should connect to the test container"),
            );
            cache
        },
    )
    .await;
}

/// The server-side TTL is the one from the creating call: later increments neither extend nor
/// replace it, and a counter that already existed without an expiry keeps having none.
#[tokio::test]
async fn increment_sets_the_server_ttl_only_on_create() {
    let (container, cache) = redis_cache().await;
    let client = redis::Client::open(container.url()).expect("redis client should open");
    let mut conn = client
        .get_multiplexed_async_connection()
        .await
        .expect("redis connection should establish");

    let key = unique_key("increment-ttl");
    assert_eq!(cache.increment(&key, 1, Some(100)).await, Some(1));
    let created: i64 = conn.ttl(&key).await.expect("TTL");
    assert!((99..=100).contains(&created), "{created}");
    assert_eq!(cache.increment(&key, 1, Some(10_000)).await, Some(2));
    let after: i64 = conn.ttl(&key).await.expect("TTL");
    assert!((99..=100).contains(&after), "{after}");

    let persistent = unique_key("increment-persistent");
    conn.set::<_, _, ()>(&persistent, "5")
        .await
        .expect("seed a counter without expiry");
    assert_eq!(cache.increment(&persistent, 1, Some(100)).await, Some(6));
    let no_expiry: i64 = conn.ttl(&persistent).await.expect("TTL");
    assert_eq!(no_expiry, -1, "an existing key keeps its (absent) expiry");

    let zero = unique_key("increment-zero-ttl");
    assert_eq!(cache.increment(&zero, 3, Some(0)).await, Some(3));
    let exists: bool = conn.exists(&zero).await.expect("EXISTS");
    assert!(!exists, "a zero TTL retains nothing");

    conn.del::<_, ()>(&[key, persistent])
        .await
        .expect("clean up counters");
}

/// Incrementing a key of another Redis type is rejected without touching it, and like other
/// WRONGTYPE replies it does not open the fallback circuit or create a local counter.
#[tokio::test]
async fn increment_on_a_wrongtype_key_is_rejected_without_degrading() {
    let (container, cache) = redis_cache().await;
    let client = redis::Client::open(container.url()).expect("redis client should open");
    let mut conn = client
        .get_multiplexed_async_connection()
        .await
        .expect("redis connection should establish");
    let list_key = unique_key("increment-wrongtype");
    conn.rpush::<_, _, ()>(&list_key, "item")
        .await
        .expect("seed a list key");

    assert_eq!(cache.increment(&list_key, 1, Some(60)).await, None);
    assert_eq!(cache.increment(&list_key, 1, Some(60)).await, None);
    let length: usize = conn.llen(&list_key).await.expect("LLEN");
    assert_eq!(length, 1);
    cache
        .health_check()
        .await
        .expect("a rejected increment must not open the fallback circuit");

    conn.del::<_, ()>(&list_key)
        .await
        .expect("clean up list key");
}
