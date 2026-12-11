//! Integration tests for Redis backend edge semantics against a real server.
//!
//! These tests pin the zero-TTL contract and the circuit-breaker error classification that the
//! fake-driver unit tests cover mechanically: a real Redis rejects `SETEX 0`, and a real
//! `WRONGTYPE` reply is a command error that must not degrade the backend.

#![expect(
    clippy::indexing_slicing,
    clippy::let_underscore_must_use,
    reason = "test code: a panic fails the test"
)]

use aster_forge_cache::CacheBackend;
use aster_forge_test::{
    redis::{AuthenticatedRedisTestContainer, RedisTestContainer},
    suite::TestContainerSuite,
};
use aster_forge_utils::url::CredentialedUrl;
use redis::AsyncCommands;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{OnceLock, atomic};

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

async fn redis_cache() -> (RedisTestContainer, std::sync::Arc<dyn CacheBackend>) {
    let container = RedisTestContainer::start(test_suite()).await;
    let cache = connect_redis(container.url(), 60)
        .await
        .expect("Redis cache should connect to the test container");
    (container, cache)
}

/// The cache [`create_cache`](aster_forge_cache::create_cache) builds from a base URL and raw
/// credentials under `policy`.
async fn connect_with_password(
    container: &AuthenticatedRedisTestContainer,
    password: &str,
    policy: aster_forge_cache::CacheBackendFailurePolicy,
) -> Result<std::sync::Arc<dyn CacheBackend>, aster_forge_cache::CacheError> {
    aster_forge_cache::create_cache(
        &aster_forge_cache::CacheConfig {
            backend: "redis".to_owned(),
            endpoint: CredentialedUrl::Credentials {
                base_url: container.base_url().into(),
                username: None,
                password: Some(password.to_owned()),
            },
            default_ttl: 60,
        },
        policy,
        aster_forge_cache::CacheMetrics::disabled(),
    )
    .await
}

#[tokio::test]
async fn raw_reserved_password_connects_and_round_trips_cache_data() {
    let password = "cache#[]{}^+=*@:/?%Special";
    let container = AuthenticatedRedisTestContainer::start(password).await;
    let cache = connect_with_password(
        &container,
        password,
        aster_forge_cache::CacheBackendFailurePolicy::ReturnError,
    )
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
}

/// A real `requirepass` server refusing the password, through the lazy connection manager:
/// Redis answered, so it is a misconfiguration under either policy, never an outage, and
/// `FallbackToMemory` refuses to start instead of running on the fallback (#388). The
/// classification is the driver's typed kind (`AuthenticationFailed`), not its message, and the
/// error never carries the password, raw or percent-encoded.
#[tokio::test]
async fn a_wrong_password_refuses_startup_under_either_policy() {
    let container = AuthenticatedRedisTestContainer::start("cache-right-password").await;
    let wrong_password = "wrong#cache-secret";
    for policy in [
        aster_forge_cache::CacheBackendFailurePolicy::ReturnError,
        aster_forge_cache::CacheBackendFailurePolicy::FallbackToMemory,
    ] {
        let Err(error) = connect_with_password(&container, wrong_password, policy).await else {
            panic!("{policy:?}: a wrong password is a configuration error, not an outage");
        };
        assert!(!error.is_unavailable(), "{policy:?}: {error:?}");
        let aster_forge_cache::CacheError::RedisClient(
            aster_forge_redis::RedisClientError::Connect(driver),
        ) = &error
        else {
            panic!("{policy:?}: {error:?}");
        };
        assert_eq!(
            driver.kind(),
            redis::ErrorKind::AuthenticationFailed,
            "{policy:?}"
        );
        let message = format!("{error} {error:?}");
        assert!(!message.contains(wrong_password), "{message}");
        assert!(!message.contains("wrong%23cache-secret"), "{message}");
    }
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

    assert_eq!(
        cache
            .set_bytes_if_absent(&key, b"v".to_vec(), Some(0))
            .await,
        aster_forge_cache::SetIfAbsent::Claimed
    );
    assert_eq!(cache.get_bytes(&key).await, None);
    assert_eq!(
        cache
            .set_bytes_if_absent(&key, b"v2".to_vec(), Some(0))
            .await,
        aster_forge_cache::SetIfAbsent::Claimed,
        "nothing is retained, so a second zero-TTL insert also succeeds"
    );

    cache.set_bytes(&key, b"live".to_vec(), Some(60)).await;
    assert_eq!(
        cache
            .set_bytes_if_absent(&key, b"v".to_vec(), Some(0))
            .await,
        aster_forge_cache::SetIfAbsent::NotClaimed,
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
                let cache: std::sync::Arc<dyn CacheBackend> = connect_redis(&url, 3_600)
                    .await
                    .expect("Redis cache should connect to the test container");
                cache
            }
        },
        || async move {
            let cache: std::sync::Arc<dyn CacheBackend> = connect_redis(&default_ttl_url, 1)
                .await
                .expect("Redis cache should connect to the test container");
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

// ----- GCRA against the Redis server clock -----

/// The storage layout of a GCRA bucket (a persistence contract): a reserved prefix no UTF-8
/// key can produce, then the caller's key.
const GCRA_KEY_PREFIX: &[u8] = b"\xff\xfeaster-forge-gcra\0";

fn gcra_key(key: &str) -> Vec<u8> {
    [GCRA_KEY_PREFIX, key.as_bytes()].concat()
}

/// Removes the buckets a test created, also when an assertion fails.
struct GcraKeys {
    url: String,
    keys: Vec<String>,
}

impl GcraKeys {
    fn new(url: &str) -> Self {
        Self {
            url: url.to_string(),
            keys: Vec::new(),
        }
    }

    fn key(&mut self, name: &str) -> String {
        let key = unique_key(name);
        self.keys.push(key.clone());
        key
    }
}

impl Drop for GcraKeys {
    fn drop(&mut self) {
        if let Ok(mut conn) =
            redis::Client::open(self.url.as_str()).and_then(|client| client.get_connection())
        {
            for key in &self.keys {
                let _: redis::RedisResult<()> =
                    redis::cmd("DEL").arg(gcra_key(key)).query(&mut conn);
            }
        }
    }
}

fn gcra_limit(period: std::time::Duration, burst: u32) -> aster_forge_cache::GcraLimit {
    aster_forge_cache::GcraLimit::new(period, std::num::NonZeroU32::new(burst).unwrap()).unwrap()
}

/// A caller clock far from real time: Redis must ignore it and use its own.
fn wrong_clock() -> aster_forge_utils::time::ManualClock {
    aster_forge_utils::time::ManualClock::new(chrono::DateTime::UNIX_EPOCH)
}

/// A GCRA limiter on `cache` after the startup checks (the shared test container does not
/// evict). Its clock is far from real time: Redis must ignore it and use its own.
async fn limiter_on(cache: &std::sync::Arc<dyn CacheBackend>) -> aster_forge_cache::GcraLimiter {
    aster_forge_cache::GcraLimiter::new(
        std::sync::Arc::clone(cache),
        aster_forge_cache::RedisEvictionPolicy::RequireNoEviction,
        std::sync::Arc::new(wrong_clock()),
    )
    .await
    .expect("the test container passes the GCRA startup checks")
}

/// Redis is shared by every instance, and so is a limiter built on it.
#[tokio::test]
async fn redis_is_shared_scope_and_so_is_its_limiter() {
    let (_container, cache) = redis_cache().await;
    assert_eq!(cache.scope(), aster_forge_cache::CacheScope::Shared);
    let limiter = limiter_on(&cache).await;
    assert_eq!(limiter.scope(), aster_forge_cache::CacheScope::Shared);
    assert_eq!(limiter.backend_name(), "redis");
}

/// A URL for a database of its own, so raw key checks cannot meet other tests' keys.
fn own_database(url: &str, database: u8) -> String {
    let base = url.rsplit_once('/').map_or(url, |(base, _)| base);
    format!("{base}/{database}")
}

/// Redis decides with its own clock: a burst, then limited for at most one period, with the
/// caller's clock ignored.
#[tokio::test]
async fn gcra_decides_with_the_redis_server_clock() {
    use aster_forge_cache::{GcraDecision, GcraFallback, GcraSource};
    let container = RedisTestContainer::start(test_suite()).await;
    let url = own_database(container.url(), 14);
    let cache = connect_redis(&url, 60)
        .await
        .expect("Redis cache should connect to the test container");
    let limiter = limiter_on(&cache).await;
    let mut keys = GcraKeys::new(&url);
    let key = keys.key("gcra-server-clock");
    let period = std::time::Duration::from_secs(30);
    let limit = gcra_limit(period, 3);
    for remaining in [2, 1, 0] {
        let outcome = limiter
            .acquire(&key, limit, GcraFallback::Refuse)
            .await
            .unwrap();
        assert_eq!(outcome.decision(), GcraDecision::Allowed { remaining });
        assert_eq!(outcome.source(), GcraSource::Backend);
    }
    let GcraDecision::Limited { retry_after } = limiter
        .acquire(&key, limit, GcraFallback::Refuse)
        .await
        .unwrap()
        .decision()
    else {
        panic!("the fourth attempt must be limited");
    };
    assert!(
        retry_after > std::time::Duration::ZERO && retry_after <= period,
        "{retry_after:?}"
    );
    // The bucket is invisible to the byte API, and byte calls on the same name leave it alone.
    assert_eq!(cache.get_bytes(&key).await, None);
    cache.set_bytes(&key, b"0".to_vec(), Some(60)).await;
    cache.delete(&key).await;
    cache
        .invalidate_group(&aster_forge_cache::CacheGroup::new("bucket"))
        .await;
    assert!(
        !limiter
            .acquire(&key, limit, GcraFallback::Refuse)
            .await
            .unwrap()
            .is_allowed()
    );
}

/// The key's deadline is exactly `ceil(TAT / 1000) + 1` ms (absolute, independent of when the
/// write ran), so it never expires before its TAT and at most two milliseconds after; a limited
/// attempt leaves the deadline alone. The period has a sub-millisecond remainder to exercise
/// rounding.
#[tokio::test]
async fn gcra_keys_expire_at_the_tat_never_before() {
    use aster_forge_cache::GcraFallback;
    let (container, cache) = redis_cache().await;
    let limiter = limiter_on(&cache).await;
    let client = redis::Client::open(container.url()).expect("redis client should open");
    let mut conn = client
        .get_multiplexed_async_connection()
        .await
        .expect("redis connection should establish");
    let mut keys = GcraKeys::new(container.url());
    let key = keys.key("gcra-expiry");
    let limit = gcra_limit(std::time::Duration::from_micros(30_000_500), 2);
    for _ in 0..2 {
        assert!(
            limiter
                .acquire(&key, limit, GcraFallback::Refuse)
                .await
                .unwrap()
                .is_allowed()
        );
    }
    let tat: String = conn.get(gcra_key(&key)).await.expect("GET");
    let tat: u64 = tat.parse().expect("a canonical TAT");
    let expire_at: i64 = redis::cmd("PEXPIRETIME")
        .arg(gcra_key(&key))
        .query_async(&mut conn)
        .await
        .expect("PEXPIRETIME");
    let expire_at = u64::try_from(expire_at).expect("an expiry is set");
    assert!(expire_at * 1_000 >= tat, "never before the TAT");
    assert_eq!(expire_at, tat.div_ceil(1_000) + 1, "TAT {tat}");
    assert!(
        !limiter
            .acquire(&key, limit, GcraFallback::Refuse)
            .await
            .unwrap()
            .is_allowed()
    );
    let after: i64 = redis::cmd("PEXPIRETIME")
        .arg(gcra_key(&key))
        .query_async(&mut conn)
        .await
        .expect("PEXPIRETIME");
    assert_eq!(
        u64::try_from(after).unwrap(),
        expire_at,
        "a limited attempt leaves the expiry alone"
    );
}

/// A concurrent burst spread over several connections (as several instances would) admits
/// exactly the burst.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn gcra_burst_over_several_connections_admits_exactly_the_burst() {
    use aster_forge_cache::{GcraDecision, GcraFallback};
    let container = RedisTestContainer::start(test_suite()).await;
    let mut limiters = Vec::new();
    for _ in 0..4 {
        let cache: std::sync::Arc<dyn CacheBackend> = connect_redis(container.url(), 60)
            .await
            .expect("Redis cache should connect to the test container");
        limiters.push(limiter_on(&cache).await);
    }
    let mut keys = GcraKeys::new(container.url());
    for burst in [1_u32, 5, 47] {
        let key = keys.key("gcra-race");
        let limit = gcra_limit(std::time::Duration::from_mins(1), burst);
        let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(48));
        let tasks: Vec<_> = (0..48)
            .map(|index| {
                let limiter = limiters[index % limiters.len()].clone();
                let (barrier, key) = (std::sync::Arc::clone(&barrier), key.clone());
                tokio::spawn(async move {
                    barrier.wait().await;
                    limiter
                        .acquire(&key, limit, GcraFallback::Refuse)
                        .await
                        .unwrap()
                        .decision()
                })
            })
            .collect();
        let mut admitted = Vec::new();
        for task in tasks {
            match task.await.unwrap() {
                GcraDecision::Allowed { remaining } => admitted.push(remaining),
                GcraDecision::Limited { .. } => {}
                GcraDecision::Refused { reason } => panic!("refused: {reason:?}"),
            }
        }
        admitted.sort_unstable();
        assert_eq!(admitted, (0..burst).collect::<Vec<_>>(), "burst {burst}");
    }
}

/// A key of another type at a bucket's place is corrupt state, never a fallback, and does not
/// degrade the backend; a group invalidation neither fails on nor removes reserved keys.
#[tokio::test]
async fn gcra_corrupt_state_and_invalidation_leave_buckets_alone() {
    use aster_forge_cache::{GcraError, GcraFallback};
    let container = RedisTestContainer::start(test_suite()).await;
    let url = own_database(container.url(), 15);
    let cache = connect_redis(&url, 60)
        .await
        .expect("Redis cache should connect to the test container");
    let limiter = limiter_on(&cache).await;
    let client = redis::Client::open(url.as_str()).expect("redis client should open");
    let mut conn = client
        .get_multiplexed_async_connection()
        .await
        .expect("redis connection should establish");
    let mut keys = GcraKeys::new(&url);
    let planted = keys.key("gcra-wrongtype");
    conn.rpush::<_, _, ()>(gcra_key(&planted), "item")
        .await
        .expect("plant a list at the bucket's key");
    let limit = gcra_limit(std::time::Duration::from_secs(30), 1);
    for fallback in [GcraFallback::Local, GcraFallback::Refuse] {
        assert_eq!(
            limiter.acquire(&planted, limit, fallback).await,
            Err(GcraError::CorruptState)
        );
    }
    cache
        .health_check()
        .await
        .expect("corrupt state must not open the fallback circuit");

    let live = keys.key("gcra-live");
    assert!(
        limiter
            .acquire(&live, limit, GcraFallback::Refuse)
            .await
            .unwrap()
            .is_allowed()
    );
    let group = aster_forge_cache::CacheGroup::new("gcra-neighbour").child(unique_key("group"));
    let lookup = cache.lookup_in_group(&group, "entry").await;
    assert_eq!(
        cache
            .fill_in_group(lookup.fill, b"x".to_vec(), Some(60))
            .await,
        aster_forge_cache::FillOutcome::Stored
    );
    cache.invalidate_group(&group).await;
    assert_eq!(
        cache.lookup_in_group(&group, "entry").await.value,
        None,
        "group entries are invalidated"
    );
    let exists: bool = conn.exists(gcra_key(&live)).await.expect("EXISTS");
    assert!(exists, "buckets are not");
    let length: usize = conn.llen(gcra_key(&planted)).await.expect("LLEN");
    assert_eq!(length, 1);
}

/// Creates an ACL user with every command, then `rules`, and returns its URL.
async fn acl_user(
    conn: &mut redis::aio::MultiplexedConnection,
    base: &str,
    user: &str,
    rules: &[&str],
) -> String {
    let mut command = redis::cmd("ACL");
    command
        .arg("SETUSER")
        .arg(user)
        .arg("on")
        .arg(">secret-pass")
        .arg("~*")
        .arg("+@all");
    for rule in rules {
        command.arg(*rule);
    }
    command
        .query_async::<()>(conn)
        .await
        .expect("create an ACL user");
    base.replacen("redis://", &format!("redis://{user}:secret-pass@"), 1)
}

async fn drop_acl_user(conn: &mut redis::aio::MultiplexedConnection, user: &str) {
    redis::cmd("ACL")
        .arg("DELUSER")
        .arg(user)
        .query_async::<()>(conn)
        .await
        .expect("remove the ACL user");
}

async fn admin_connection(container: &RedisTestContainer) -> redis::aio::MultiplexedConnection {
    redis::Client::open(container.url())
        .expect("redis client should open")
        .get_multiplexed_async_connection()
        .await
        .expect("redis connection should establish")
}

/// The startup checks run in `GcraLimiter::new`, not in cache construction; the test container
/// (Redis 7, no `maxmemory`) passes them under both eviction settings.
#[tokio::test]
async fn the_limiter_checks_the_redis_version_and_eviction_setting() {
    use aster_forge_cache::{GcraLimiter, RedisEvictionPolicy};
    let (_container, cache) = redis_cache().await;
    for eviction in [
        RedisEvictionPolicy::RequireNoEviction,
        RedisEvictionPolicy::AcceptEvictionRisk,
    ] {
        GcraLimiter::new(
            std::sync::Arc::clone(&cache),
            eviction,
            std::sync::Arc::new(aster_forge_utils::time::SystemClock),
        )
        .await
        .expect("Redis 7 without maxmemory passes");
    }
}

/// Review regression (round 5): a permission error inside the script is a command error, not
/// corrupt state. Cache construction runs no `INFO`, so a user without `INFO` gets a working
/// cache, and only a GCRA limiter refuses to start, with Redis's error.
#[tokio::test]
async fn gcra_permission_errors_are_command_errors_and_refused_checks_stop_the_limiter() {
    use aster_forge_cache::{
        GcraError, GcraFallback, GcraLimiter, GcraStartupError, RedisEvictionPolicy,
    };
    let container = RedisTestContainer::start(test_suite()).await;
    let mut conn = admin_connection(&container).await;
    let suffix = std::process::id();
    let no_get = format!("gcra-no-get-{suffix}");
    let no_info = format!("gcra-no-info-{suffix}");
    let no_get_url = acl_user(&mut conn, container.url(), &no_get, &["-get"]).await;
    let no_info_url = acl_user(&mut conn, container.url(), &no_info, &["-info"]).await;

    let mut keys = GcraKeys::new(container.url());
    let key = keys.key("gcra-acl");
    let cache: std::sync::Arc<dyn CacheBackend> = connect_redis(&no_get_url, 60)
        .await
        .expect("Redis cache should connect");
    let limiter = limiter_on(&cache).await;
    // Plant a value so the script reaches its GET.
    conn.set::<_, _, ()>(gcra_key(&key), "1")
        .await
        .expect("plant a TAT");
    for fallback in [GcraFallback::Local, GcraFallback::Refuse] {
        assert_eq!(
            limiter
                .acquire(
                    &key,
                    gcra_limit(std::time::Duration::from_secs(30), 1),
                    fallback
                )
                .await,
            Err(GcraError::CommandFailed)
        );
    }

    let cache: std::sync::Arc<dyn CacheBackend> = connect_redis(&no_info_url, 60)
        .await
        .expect("cache construction needs no INFO");
    let byte_key = unique_key("gcra-no-info-bytes");
    cache.set_bytes(&byte_key, b"v".to_vec(), Some(60)).await;
    assert_eq!(cache.get_bytes(&byte_key).await, Some(b"v".to_vec()));
    cache.delete(&byte_key).await;
    for eviction in [
        RedisEvictionPolicy::RequireNoEviction,
        RedisEvictionPolicy::AcceptEvictionRisk,
    ] {
        match GcraLimiter::new(
            std::sync::Arc::clone(&cache),
            eviction,
            std::sync::Arc::new(aster_forge_utils::time::SystemClock),
        )
        .await
        {
            Err(GcraStartupError::RedisCheckRefused {
                command: "INFO server",
                error,
            }) => assert_refused_without_echo(&error),
            Err(other) => panic!("an ACL-denied INFO must refuse the limiter, got {other:?}"),
            Ok(_) => panic!("an ACL-denied INFO must refuse the limiter"),
        }
    }

    drop_acl_user(&mut conn, &no_get).await;
    drop_acl_user(&mut conn, &no_info).await;
}

/// Review regression (round 6): on the oldest supported Redis (5.0) with
/// `lua-replicate-commands no`, an admitting acquisition still writes its TAT: the script turns
/// on effects replication before reading `TIME`. This also runs the startup checks and the whole
/// script on 5.0.
#[tokio::test]
async fn gcra_runs_on_redis_5_without_script_effects_replication() {
    use aster_forge_cache::{GcraDecision, GcraFallback};
    use testcontainers::core::{IntoContainerPort, WaitFor};
    use testcontainers::runners::AsyncRunner;
    use testcontainers::{GenericImage, ImageExt};

    let container = GenericImage::new("redis", "5.0-alpine")
        .with_exposed_port(6379.tcp())
        .with_wait_for(WaitFor::message_on_stdout("Ready to accept connections"))
        .with_cmd(["redis-server", "--lua-replicate-commands", "no"])
        .start()
        .await
        .expect("a Redis 5.0 container should start");
    let port = container
        .get_host_port_ipv4(6379.tcp())
        .await
        .expect("the Redis 5.0 port should be mapped");
    let cache: std::sync::Arc<dyn CacheBackend> =
        connect_redis(&format!("redis://127.0.0.1:{port}/0"), 60)
            .await
            .expect("Redis cache should connect");
    let limiter = limiter_on(&cache).await;
    let limit = gcra_limit(std::time::Duration::from_secs(30), 2);
    let mut decisions = Vec::new();
    for _ in 0..3 {
        decisions.push(
            limiter
                .acquire("gcra-redis-5", limit, GcraFallback::Refuse)
                .await
                .expect("Redis 5.0 decides")
                .decision(),
        );
    }
    assert_eq!(decisions[0], GcraDecision::Allowed { remaining: 1 });
    assert_eq!(decisions[1], GcraDecision::Allowed { remaining: 0 });
    assert!(
        matches!(decisions[2], GcraDecision::Limited { retry_after }
            if retry_after > std::time::Duration::ZERO
                && retry_after <= std::time::Duration::from_secs(30)),
        "{decisions:?}"
    );
}

/// An evicting Redis (`maxmemory 64mb`, `allkeys-lru`): the cache itself works, the default
/// `require_no_eviction` refuses to start a limiter and names the setting found and the
/// alternative, and `accept_eviction_risk` starts with one warning naming the policy.
#[tokio::test]
async fn the_redis_eviction_setting_is_checked_against_a_real_redis() {
    use aster_forge_cache::{GcraLimiter, GcraStartupError, RedisEvictionPolicy};
    use testcontainers::core::{IntoContainerPort, WaitFor};
    use testcontainers::runners::AsyncRunner;
    use testcontainers::{GenericImage, ImageExt};

    let container = GenericImage::new("redis", "7-alpine")
        .with_exposed_port(6379.tcp())
        .with_wait_for(WaitFor::message_on_stdout("Ready to accept connections"))
        .with_cmd([
            "redis-server",
            "--maxmemory",
            "64mb",
            "--maxmemory-policy",
            "allkeys-lru",
        ])
        .start()
        .await
        .expect("an evicting Redis container should start");
    let port = container
        .get_host_port_ipv4(6379.tcp())
        .await
        .expect("the Redis port should be mapped");
    let cache: std::sync::Arc<dyn CacheBackend> =
        connect_redis(&format!("redis://127.0.0.1:{port}/0"), 60)
            .await
            .expect("an evicting Redis is a fine general-purpose cache");
    cache.set_bytes("byte", b"v".to_vec(), Some(60)).await;
    assert_eq!(cache.get_bytes("byte").await, Some(b"v".to_vec()));

    match GcraLimiter::new(
        std::sync::Arc::clone(&cache),
        RedisEvictionPolicy::default(),
        std::sync::Arc::new(aster_forge_utils::time::SystemClock),
    )
    .await
    {
        Err(error @ GcraStartupError::RedisEvictionUnsafe { .. }) => {
            assert!(
                matches!(
                    &error,
                    GcraStartupError::RedisEvictionUnsafe {
                        maxmemory: 67_108_864,
                        policy,
                    } if policy == "allkeys-lru"
                ),
                "{error:?}"
            );
            assert!(
                error
                    .to_string()
                    .contains("redis_eviction = \"accept_eviction_risk\""),
                "{error}"
            );
        }
        Err(other) => panic!("the default must refuse an evicting Redis, got {other:?}"),
        Ok(_) => panic!("the default must refuse an evicting Redis"),
    }

    let logs = aster_forge_logging::test_support::CapturedLogs::new();
    let accepted = logs
        .capture_future(GcraLimiter::new(
            std::sync::Arc::clone(&cache),
            RedisEvictionPolicy::AcceptEvictionRisk,
            std::sync::Arc::new(aster_forge_utils::time::SystemClock),
        ))
        .await;
    assert!(
        accepted.is_ok(),
        "accept_eviction_risk starts on an evicting Redis"
    );
    let text = logs.text();
    let warnings: Vec<_> = text.lines().filter(|line| line.contains("WARN")).collect();
    assert_eq!(warnings.len(), 1, "{text}");
    assert!(warnings[0].contains("allkeys-lru"), "{text}");
}

/// Review regression (remote round 1): an ACL that allows `INFO server` but not `INFO memory`.
/// `accept_eviction_risk` starts with one warning; `require_no_eviction` refuses with Redis's
/// error.
#[tokio::test]
async fn an_acl_denying_info_memory_stops_only_require_no_eviction() {
    use aster_forge_cache::{GcraLimiter, GcraStartupError, RedisEvictionPolicy};
    let container = RedisTestContainer::start(test_suite()).await;
    let mut conn = admin_connection(&container).await;
    let user = format!("gcra-info-server-only-{}", std::process::id());
    let url = acl_user(
        &mut conn,
        container.url(),
        &user,
        &["-info", "+info|server"],
    )
    .await;
    let cache: std::sync::Arc<dyn CacheBackend> = connect_redis(&url, 60)
        .await
        .expect("Redis cache should connect");

    let logs = aster_forge_logging::test_support::CapturedLogs::new();
    let accepted = logs
        .capture_future(GcraLimiter::new(
            std::sync::Arc::clone(&cache),
            RedisEvictionPolicy::AcceptEvictionRisk,
            std::sync::Arc::new(aster_forge_utils::time::SystemClock),
        ))
        .await;
    assert!(
        accepted.is_ok(),
        "accept_eviction_risk starts without INFO memory"
    );
    let text = logs.text();
    let warnings: Vec<_> = text.lines().filter(|line| line.contains("WARN")).collect();
    assert_eq!(warnings.len(), 1, "{text}");
    assert!(warnings[0].contains("INFO memory"), "{text}");

    match GcraLimiter::new(
        cache,
        RedisEvictionPolicy::RequireNoEviction,
        std::sync::Arc::new(aster_forge_utils::time::SystemClock),
    )
    .await
    {
        Err(GcraStartupError::RedisCheckRefused {
            command: "INFO memory",
            error,
        }) => assert_refused_without_echo(&error),
        Err(other) => panic!("require_no_eviction must refuse to start, got {other:?}"),
        Ok(_) => panic!("require_no_eviction must not start without INFO memory"),
    }
    drop_acl_user(&mut conn, &user).await;
}

/// Review regression (local round 9): a refused `PEXPIREAT` (an ACL here; a renamed command on
/// Redis 5) fails the call, and the bucket the script already wrote still expires, since the
/// `SET` carries a relative `PX`.
#[tokio::test]
async fn a_refused_pexpireat_still_leaves_an_expiring_bucket() {
    use aster_forge_cache::{GcraError, GcraFallback};
    let container = RedisTestContainer::start(test_suite()).await;
    let mut conn = admin_connection(&container).await;
    let user = format!("gcra-no-pexpireat-{}", std::process::id());
    let url = acl_user(&mut conn, container.url(), &user, &["-pexpireat"]).await;
    let mut keys = GcraKeys::new(container.url());
    let fresh = keys.key("gcra-acl-pexpireat");
    let cache: std::sync::Arc<dyn CacheBackend> = connect_redis(&url, 60)
        .await
        .expect("Redis cache should connect");
    let limiter = limiter_on(&cache).await;
    assert_eq!(
        limiter
            .acquire(
                &fresh,
                gcra_limit(std::time::Duration::from_secs(30), 1),
                GcraFallback::Refuse
            )
            .await,
        Err(GcraError::CommandFailed)
    );
    let ttl: i64 = redis::cmd("PTTL")
        .arg(gcra_key(&fresh))
        .query_async(&mut conn)
        .await
        .expect("PTTL");
    assert!(
        (1..=30_002).contains(&ttl),
        "the written bucket still expires: {ttl}"
    );
    drop_acl_user(&mut conn, &user).await;
}

/// Redis refused an `INFO` with `NOPERM`: the limiter's error carries the driver error as a
/// source that names only the kind and code, never Redis's reply.
fn assert_refused_without_echo(error: &aster_forge_redis::RedisDriverError) {
    assert_eq!(
        error.kind(),
        redis::ErrorKind::Server(redis::ServerErrorKind::NoPerm)
    );
    assert!(!error.is_unavailable());
    assert!(
        error.redis_error().to_string().contains("no permissions"),
        "{:?}",
        error.redis_error()
    );
    let text = format!("{error} {error:?}");
    assert!(!text.contains("no permissions"), "{text}");
}
