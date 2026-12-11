//! Cache groups against a real Redis: the generation keys' lifetimes, an evicted generation, and
//! an invalidation that touches no entry whatever the group holds. The backend-independent
//! contract runs from `tests/cache.rs`.

#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use aster_forge_cache::{CacheBackend, CacheGroup};
use aster_forge_test::{redis::RedisTestContainer, suite::TestContainerSuite};
use redis::AsyncCommands;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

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

/// The shared container keeps data across runs and a PID can repeat, so groups carry a random
/// run id.
fn unique(name: &str) -> String {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    static RUN: OnceLock<u64> = OnceLock::new();
    format!(
        "{:016x}:{}:{name}",
        RUN.get_or_init(rand::random::<u64>),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    )
}

/// A URL for database `database` of the container.
fn own_database(url: &str, database: u8) -> String {
    let base = url.rsplit_once('/').map_or(url, |(base, _)| base);
    format!("{base}/{database}")
}

async fn connect(
    url: &str,
) -> (
    std::sync::Arc<dyn CacheBackend>,
    redis::aio::MultiplexedConnection,
) {
    let cache = connect_redis(url, 60)
        .await
        .expect("Redis cache should connect to the test container");
    let conn = redis::Client::open(url)
        .expect("redis client should open")
        .get_multiplexed_async_connection()
        .await
        .expect("redis connection should establish");
    (cache, conn)
}

/// The Redis key of a level's generation, as the backend builds it: the reserved prefix, then
/// each segment as an 8-byte big-endian length and its bytes.
fn generation_key(segments: &[&str]) -> Vec<u8> {
    let mut key = b"\xff\xfdaster-forge-group-generation\0".to_vec();
    for segment in segments {
        key.extend_from_slice(&(segment.len() as u64).to_be_bytes());
        key.extend_from_slice(segment.as_bytes());
    }
    key
}

async fn fill(cache: &dyn CacheBackend, group: &CacheGroup, leaf: &str, value: &[u8], ttl: u64) {
    let lookup = cache.lookup_in_group(group, leaf).await;
    assert_eq!(
        cache
            .fill_in_group(lookup.fill, value.to_vec(), Some(ttl))
            .await,
        aster_forge_cache::FillOutcome::Stored
    );
}

/// A lookup creates a missing generation for the fill window and keeps an existing one at least
/// that long; a fill keeps every level's generation live at least as long as the entry, and
/// never shortens it. The root is shared with earlier runs of the persistent container, so only
/// the new child's lifetime has an upper bound here.
#[tokio::test]
async fn generations_outlive_their_entries() {
    let container = RedisTestContainer::start(test_suite()).await;
    let (cache, mut conn) = connect(container.url()).await;
    let child = unique("lifetimes");
    let group = CacheGroup::new("lifetimes").child(&child);
    let root_key = generation_key(&["lifetimes"]);
    let child_key = generation_key(&["lifetimes", &child]);

    let lookup = cache.lookup_in_group(&group, "a").await;
    let child_ttl: i64 = conn.pttl(&child_key).await.expect("PTTL");
    assert!((50_000..=60_000).contains(&child_ttl), "{child_ttl}");
    let root_ttl: i64 = conn.pttl(&root_key).await.expect("PTTL");
    assert!(root_ttl >= 50_000, "{root_ttl}");
    for key in [&root_key, &child_key] {
        let generation: Vec<u8> = conn.get(key).await.expect("GET");
        assert_eq!(generation.len(), 16);
    }
    assert_eq!(
        cache
            .fill_in_group(lookup.fill, b"long".to_vec(), Some(600))
            .await,
        aster_forge_cache::FillOutcome::Stored
    );
    for key in [&root_key, &child_key] {
        let ttl: i64 = conn.pttl(key).await.expect("PTTL");
        assert!(ttl >= 590_000, "{ttl}");
    }
    let child_ttl: i64 = conn.pttl(&child_key).await.expect("PTTL");
    assert!(child_ttl <= 600_000, "{child_ttl}");

    // A shorter fill keeps the longer lifetime on both levels.
    fill(cache.as_ref(), &group, "b", b"short", 5).await;
    for key in [&root_key, &child_key] {
        let ttl: i64 = conn.pttl(key).await.expect("PTTL");
        assert!(ttl > 590_000, "{ttl}");
    }
}

/// A generation key that disappears (evicted under memory pressure, or expired) costs a miss,
/// never an old value: the next lookup draws a new generation, which no old entry carries.
#[tokio::test]
async fn an_evicted_generation_is_a_miss_never_a_stale_hit() {
    let container = RedisTestContainer::start(test_suite()).await;
    let (cache, mut conn) = connect(container.url()).await;
    // The root is deleted below, so it is this run's own: a `&'static str` made from a unique name.
    let root: &'static str = Box::leak(unique("evicted").into_boxed_str());
    let child = unique("evicted-child");
    let group = CacheGroup::new(root).child(&child);
    let child_key = generation_key(&[root, &child]);
    fill(cache.as_ref(), &group, "a", b"old", 600).await;
    let before: Vec<u8> = conn.get(&child_key).await.expect("GET");

    conn.del::<_, ()>(&child_key).await.expect("DEL");
    assert_eq!(cache.lookup_in_group(&group, "a").await.value, None);
    let after: Vec<u8> = conn.get(&child_key).await.expect("GET");
    assert_ne!(before, after);

    // The same for the root: every child misses.
    fill(cache.as_ref(), &group, "b", b"old", 600).await;
    conn.del::<_, ()>(generation_key(&[root]))
        .await
        .expect("DEL");
    assert_eq!(cache.lookup_in_group(&group, "b").await.value, None);
}

/// Invalidation deletes one generation key and touches no entry: with 10 or 10,000 entries the
/// keyspace shrinks by exactly one key, and every entry misses afterwards. (Timing is in the
/// ignored probe below, not here: a wall-clock bound would measure the machine.)
#[tokio::test]
async fn invalidation_deletes_one_key_whatever_the_group_holds() {
    let container = RedisTestContainer::start(test_suite()).await;
    let (cache, mut conn) = connect(container.url()).await;
    for entries in [10_usize, 10_000] {
        // Only this run's keys carry this segment, so counting them ignores every other test.
        let segment = unique("size");
        let group = CacheGroup::new("many").child(&segment);
        for index in 0..entries {
            fill(cache.as_ref(), &group, &index.to_string(), b"value", 600).await;
        }
        let before = keys_containing(&mut conn, &segment).await;
        assert_eq!(
            before,
            entries + 1,
            "the entries and the child's generation"
        );
        cache.invalidate_group(&group).await;
        let after = keys_containing(&mut conn, &segment).await;
        assert_eq!(
            after, entries,
            "only the generation went: {entries} entries"
        );
        for index in (0..entries).step_by(1_000) {
            assert_eq!(
                cache
                    .lookup_in_group(&group, &index.to_string())
                    .await
                    .value,
                None
            );
        }
    }
}

/// How many keys contain `segment` (a run-unique name without glob characters).
async fn keys_containing(conn: &mut redis::aio::MultiplexedConnection, segment: &str) -> usize {
    let pattern = format!("*{segment}*");
    let mut cursor = 0_u64;
    let mut count = 0;
    loop {
        let (next, keys): (u64, Vec<Vec<u8>>) = redis::cmd("SCAN")
            .arg(cursor)
            .arg("MATCH")
            .arg(&pattern)
            .arg("COUNT")
            .arg(1_000)
            .query_async(conn)
            .await
            .expect("SCAN");
        count += keys.len();
        cursor = next;
        if cursor == 0 {
            return count;
        }
    }
}

/// Before/after numbers for the PR: the old keyspace `SCAN MATCH` + `DEL` (what
/// `invalidate_prefix` did) against one group invalidation, with `n` entries in an otherwise empty
/// database. Run with `--ignored --nocapture`.
#[tokio::test]
#[ignore = "timing probe for the PR description"]
async fn measure_invalidation_against_a_keyspace_scan() {
    let container = RedisTestContainer::start(test_suite()).await;
    let url = own_database(container.url(), 12);
    let (cache, mut conn) = connect(&url).await;
    for entries in [1_000_usize, 10_000, 100_000] {
        redis::cmd("FLUSHDB")
            .query_async::<()>(&mut conn)
            .await
            .expect("FLUSHDB");
        // The old scheme: plain keys under a prefix, removed by a cursor scan.
        let mut pipe = redis::pipe();
        for index in 0..entries {
            pipe.set_ex(format!("old:{index}"), "value", 600).ignore();
        }
        pipe.query_async::<()>(&mut conn).await.expect("SET");
        let started = std::time::Instant::now();
        let mut cursor = 0_u64;
        loop {
            let (next, keys): (u64, Vec<String>) = redis::cmd("SCAN")
                .arg(cursor)
                .arg("MATCH")
                .arg("old:*")
                .arg("COUNT")
                .arg(100)
                .query_async(&mut conn)
                .await
                .expect("SCAN");
            if !keys.is_empty() {
                conn.del::<_, ()>(keys).await.expect("DEL");
            }
            cursor = next;
            if cursor == 0 {
                break;
            }
        }
        let scan = started.elapsed();

        let group = CacheGroup::new("measure").child(entries);
        for index in 0..entries {
            fill(cache.as_ref(), &group, &index.to_string(), b"value", 600).await;
        }
        let started = std::time::Instant::now();
        cache.invalidate_group(&group).await;
        let generation = started.elapsed();
        report(entries, scan, generation);
    }
}

#[expect(
    clippy::print_stdout,
    reason = "timing probe: prints the durations for a run with --nocapture"
)]
fn report(entries: usize, scan: std::time::Duration, group: std::time::Duration) {
    println!(
        "entries={entries} scan_invalidation_us={} group_invalidation_us={}",
        scan.as_micros(),
        group.as_micros()
    );
}

/// A fill whose generation extension Redis refuses (an ACL without `PEXPIRE`) publishes nothing:
/// the script extends the generations before it stores the value, and a refused command aborts
/// it. The lookup runs on an unrestricted connection; its fill is used on the restricted one.
#[tokio::test]
async fn a_refused_generation_extension_publishes_nothing() {
    let container = RedisTestContainer::start(test_suite()).await;
    let (cache, mut conn) = connect(container.url()).await;
    let user = format!("group-no-pexpire-{}", unique("acl").replace(':', "-"));
    redis::cmd("ACL")
        .arg("SETUSER")
        .arg(&user)
        .arg("on")
        .arg(">secret-pass")
        .arg("~*")
        .arg("+@all")
        .arg("-pexpire")
        .query_async::<()>(&mut conn)
        .await
        .expect("create an ACL user");
    let restricted_url =
        container
            .url()
            .replacen("redis://", &format!("redis://{user}:secret-pass@"), 1);
    let (restricted, _restricted_conn) = connect(&restricted_url).await;

    let group = CacheGroup::new("acl").child(unique("pexpire"));
    let lookup = cache.lookup_in_group(&group, "a").await;
    // 600 s outlives the 60 s generation, so the fill must extend it first.
    assert_eq!(
        restricted
            .fill_in_group(lookup.fill, b"unpublished".to_vec(), Some(600))
            .await,
        aster_forge_cache::FillOutcome::NotStored
    );
    assert_eq!(cache.lookup_in_group(&group, "a").await.value, None);
    restricted
        .health_check()
        .await
        .expect("a refused command is not an outage");
    // Control: the same pairing (lookup on the unrestricted instance, fill on the restricted
    // one) with a TTL the generations already outlive needs no PEXPIRE, and lands. So the refusal
    // above is the ACL's, not the second instance's. (The lookup cannot run on the restricted
    // instance: a miss keeps the generations live for the fill window with PEXPIRE.)
    let lookup = cache.lookup_in_group(&group, "b").await;
    assert_eq!(
        restricted
            .fill_in_group(lookup.fill, b"published".to_vec(), Some(5))
            .await,
        aster_forge_cache::FillOutcome::Stored
    );
    assert_eq!(
        cache.lookup_in_group(&group, "b").await.value,
        Some(b"published".to_vec())
    );

    redis::cmd("ACL")
        .arg("DELUSER")
        .arg(&user)
        .query_async::<()>(&mut conn)
        .await
        .expect("remove the ACL user");
}
