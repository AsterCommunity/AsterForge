//! Backend-independent `CacheBackend::increment` contract, run against the memory backend and a
//! real Redis. Every scenario works under its own key prefix, so scenarios sharing a persistent
//! Redis never see each other's keys.

use std::collections::BTreeSet;
use std::future::Future;
use std::sync::Arc;

use aster_forge_cache::{CacheBackend, MAX_COUNTER_VALUE};
use tokio::time::{Duration, Instant, sleep};

/// Long enough that no scenario sees it expire.
const LONG_TTL: Option<u64> = Some(3_600);

/// First increment creates the key holding `delta`; later ones add and return the new value; the
/// stored representation is the canonical decimal integer.
pub async fn creates_adds_and_returns_the_new_value(cache: Arc<dyn CacheBackend>, prefix: &str) {
    let key = format!("{prefix}:counter");
    assert_eq!(cache.get_bytes(&key).await, None);
    assert_eq!(cache.increment(&key, 1, LONG_TTL).await, Some(1));
    assert_eq!(cache.increment(&key, 4, LONG_TTL).await, Some(5));
    assert_eq!(cache.increment(&key, 1, LONG_TTL).await, Some(6));
    assert_eq!(cache.get_bytes(&key).await, Some(b"6".to_vec()));
    // Another key is independent.
    assert_eq!(
        cache
            .increment(&format!("{prefix}:other"), 2, LONG_TTL)
            .await,
        Some(2)
    );
    assert_eq!(cache.get_bytes(&key).await, Some(b"6".to_vec()));
}

/// A zero delta creates the counter at 0 and otherwise reads it without changing it.
pub async fn zero_delta_creates_at_zero_and_reads_without_changing(
    cache: Arc<dyn CacheBackend>,
    prefix: &str,
) {
    let key = format!("{prefix}:zero");
    assert_eq!(cache.increment(&key, 0, LONG_TTL).await, Some(0));
    assert_eq!(cache.get_bytes(&key).await, Some(b"0".to_vec()));
    assert_eq!(cache.increment(&key, 0, LONG_TTL).await, Some(0));
    assert_eq!(cache.increment(&key, 3, LONG_TTL).await, Some(3));
    assert_eq!(cache.increment(&key, 0, LONG_TTL).await, Some(3));
}

/// Values stop at `MAX_COUNTER_VALUE` (`i64::MAX`): an overflowing result or delta returns `None`
/// and leaves the key exactly as it was; nothing wraps or saturates.
pub async fn large_deltas_and_overflow_are_rejected_without_change(
    cache: Arc<dyn CacheBackend>,
    prefix: &str,
) {
    let max = MAX_COUNTER_VALUE;
    let max_text = max.to_string().into_bytes();

    let at_max = format!("{prefix}:at-max");
    assert_eq!(cache.increment(&at_max, max, LONG_TTL).await, Some(max));
    assert_eq!(cache.increment(&at_max, 1, LONG_TTL).await, None);
    assert_eq!(cache.increment(&at_max, max, LONG_TTL).await, None);
    assert_eq!(cache.get_bytes(&at_max).await, Some(max_text.clone()));
    assert_eq!(cache.increment(&at_max, 0, LONG_TTL).await, Some(max));

    let near_max = format!("{prefix}:near-max");
    assert_eq!(
        cache.increment(&near_max, max - 1, LONG_TTL).await,
        Some(max - 1)
    );
    assert_eq!(cache.increment(&near_max, 1, LONG_TTL).await, Some(max));
    assert_eq!(cache.increment(&near_max, 1, LONG_TTL).await, None);
    assert_eq!(cache.get_bytes(&near_max).await, Some(max_text));

    let large = format!("{prefix}:large");
    assert_eq!(
        cache.increment(&large, 1 << 40, LONG_TTL).await,
        Some(1 << 40)
    );
    assert_eq!(
        cache.increment(&large, 1 << 40, LONG_TTL).await,
        Some(1 << 41)
    );

    for delta in [max + 1, u64::MAX] {
        let fresh = format!("{prefix}:delta-{delta}");
        assert_eq!(cache.increment(&fresh, delta, LONG_TTL).await, None);
        assert_eq!(cache.get_bytes(&fresh).await, None, "nothing is created");
        assert_eq!(cache.increment(&large, delta, LONG_TTL).await, None);
    }
    assert_eq!(
        cache.get_bytes(&large).await,
        Some((1_u64 << 41).to_string().into_bytes())
    );
}

/// A value that is not a canonical non-negative decimal integer is never counted or modified.
pub async fn non_integer_values_are_rejected_without_change(
    cache: Arc<dyn CacheBackend>,
    prefix: &str,
) {
    for (index, value) in [
        b"abc".as_slice(),
        b"",
        b"007",
        b"-5",
        b"+5",
        b"1.5",
        b" 5",
        b"5 ",
        b"9223372036854775808",
        b"18446744073709551615",
        b"\xff\xfe",
        br#"{"count":1}"#,
    ]
    .into_iter()
    .enumerate()
    {
        let key = format!("{prefix}:conflict-{index}");
        cache.set_bytes(&key, value.to_vec(), LONG_TTL).await;
        assert_eq!(
            cache.increment(&key, 1, LONG_TTL).await,
            None,
            "{:?}",
            String::from_utf8_lossy(value)
        );
        assert_eq!(cache.get_bytes(&key).await, Some(value.to_vec()));
    }
    // A value written with `set_bytes` that is a valid counter is adopted.
    let adopted = format!("{prefix}:adopted");
    cache.set_bytes(&adopted, b"10".to_vec(), LONG_TTL).await;
    assert_eq!(cache.increment(&adopted, 1, LONG_TTL).await, Some(11));
    cache.set_bytes(&adopted, b"0".to_vec(), LONG_TTL).await;
    assert_eq!(cache.increment(&adopted, 2, LONG_TTL).await, Some(2));
}

/// A TTL of 0 returns the new value but retains nothing when it creates the key; on an existing
/// counter it is ignored like any TTL, so the counter keeps counting and keeps its expiry.
pub async fn zero_ttl_retains_nothing_on_create(cache: Arc<dyn CacheBackend>, prefix: &str) {
    let fresh = format!("{prefix}:fresh");
    assert_eq!(cache.increment(&fresh, 7, Some(0)).await, Some(7));
    assert_eq!(cache.get_bytes(&fresh).await, None);
    assert_eq!(cache.increment(&fresh, 7, Some(0)).await, Some(7));

    let existing = format!("{prefix}:existing");
    assert_eq!(cache.increment(&existing, 1, LONG_TTL).await, Some(1));
    assert_eq!(cache.increment(&existing, 1, Some(0)).await, Some(2));
    assert_eq!(cache.get_bytes(&existing).await, Some(b"2".to_vec()));
}

/// Polls until `key` is gone, within a bounded deadline. TTL expiry is observed on the backend's
/// own clock (moka's real-time expiry timer, or the Redis server clock), so a test waits for the
/// observable transition instead of sleeping a guessed duration and asserting on a real clock.
async fn wait_until_expired(cache: &dyn CacheBackend, key: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if cache.get_bytes(key).await.is_none() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "key {key} did not expire before the deadline"
        );
        sleep(Duration::from_millis(10)).await;
    }
}

/// The TTL is set when the key is created and later increments, even with a longer TTL, do not
/// extend it; once the key expires the next increment starts a fresh counter.
pub async fn ttl_is_set_on_create_and_never_refreshed(cache: Arc<dyn CacheBackend>, prefix: &str) {
    let key = format!("{prefix}:short");
    assert_eq!(cache.increment(&key, 1, Some(1)).await, Some(1));
    // Immediate increments still see the live counter (returning 1 after expiry would mean the
    // first TTL already elapsed); they pass LONG_TTL and must not extend the first expiry.
    assert_eq!(cache.increment(&key, 1, LONG_TTL).await, Some(2));
    assert_eq!(cache.increment(&key, 1, LONG_TTL).await, Some(3));
    wait_until_expired(cache.as_ref(), &key).await;
    assert_eq!(
        cache.get_bytes(&key).await,
        None,
        "later increments must not extend the first TTL"
    );
    assert_eq!(
        cache.increment(&key, 5, LONG_TTL).await,
        Some(5),
        "expiry resets the count"
    );
}

/// `None` uses the backend default TTL; `default_ttl_cache` must have a 1 second default.
pub async fn missing_ttl_uses_the_backend_default(
    default_ttl_cache: Arc<dyn CacheBackend>,
    prefix: &str,
) {
    let key = format!("{prefix}:default");
    assert_eq!(default_ttl_cache.increment(&key, 1, None).await, Some(1));
    assert_eq!(default_ttl_cache.get_bytes(&key).await, Some(b"1".to_vec()));
    wait_until_expired(default_ttl_cache.as_ref(), &key).await;
    assert_eq!(default_ttl_cache.get_bytes(&key).await, None);
    assert_eq!(default_ttl_cache.increment(&key, 1, None).await, Some(1));
}

/// `tasks` × `per_task` concurrent increments of one key (delta 1) end exactly at their product,
/// and every call observes a distinct value: together they are exactly `1..=total`.
pub async fn concurrent_increments_lose_no_update(cache: Arc<dyn CacheBackend>, prefix: &str) {
    const TASKS: u64 = 8;
    const PER_TASK: u64 = 50;
    let key = format!("{prefix}:concurrent");
    let barrier = Arc::new(tokio::sync::Barrier::new(8));
    let handles: Vec<_> = (0..TASKS)
        .map(|_| {
            let cache = Arc::clone(&cache);
            let key = key.clone();
            let barrier = Arc::clone(&barrier);
            tokio::spawn(async move {
                barrier.wait().await;
                let mut seen = Vec::new();
                for _ in 0..PER_TASK {
                    seen.push(cache.increment(&key, 1, LONG_TTL).await);
                }
                seen
            })
        })
        .collect();
    let mut observed = BTreeSet::new();
    for handle in handles {
        for value in handle.await.unwrap() {
            assert!(observed.insert(value.expect("increment succeeds")));
        }
    }
    let total = TASKS * PER_TASK;
    assert_eq!(observed, (1..=total).collect::<BTreeSet<_>>());
    assert_eq!(
        cache.get_bytes(&key).await,
        Some(total.to_string().into_bytes())
    );
}

/// Counters are ordinary keys: `delete`, `take_bytes` and `delete_many` remove them, and the next
/// increment starts over.
pub async fn delete_take_and_delete_many_reset_counters(
    cache: Arc<dyn CacheBackend>,
    prefix: &str,
) {
    let deleted = format!("{prefix}:deleted");
    cache.increment(&deleted, 3, LONG_TTL).await;
    cache.delete(&deleted).await;
    assert_eq!(cache.increment(&deleted, 1, LONG_TTL).await, Some(1));

    let taken = format!("{prefix}:taken");
    cache.increment(&taken, 4, LONG_TTL).await;
    assert_eq!(cache.take_bytes(&taken).await, Some(b"4".to_vec()));
    assert_eq!(cache.take_bytes(&taken).await, None);
    assert_eq!(cache.increment(&taken, 1, LONG_TTL).await, Some(1));

    let scoped = format!("{prefix}:scoped:");
    for name in ["a", "b"] {
        cache
            .increment(&format!("{scoped}{name}"), 2, LONG_TTL)
            .await;
    }
    let survivor = format!("{prefix}:survivor");
    cache.increment(&survivor, 2, LONG_TTL).await;
    cache
        .delete_many(&[format!("{scoped}a"), format!("{scoped}b")])
        .await;
    for name in ["a", "b"] {
        assert_eq!(cache.get_bytes(&format!("{scoped}{name}")).await, None);
        assert_eq!(
            cache
                .increment(&format!("{scoped}{name}"), 1, LONG_TTL)
                .await,
            Some(1)
        );
    }
    assert_eq!(cache.increment(&survivor, 1, LONG_TTL).await, Some(3));

    let many = [format!("{prefix}:many-a"), format!("{prefix}:many-b")];
    for key in &many {
        cache.increment(key, 9, LONG_TTL).await;
    }
    cache.delete_many(&many).await;
    for key in &many {
        assert_eq!(cache.increment(key, 1, LONG_TTL).await, Some(1));
    }
}

/// A conditional insert racing an increment on a fresh key always ends as one of the two
/// sequential orders: insert first (the insert wins, the increment returns 11 and leaves "11"),
/// or increment first (the insert is refused, the counter stays "1"). Never both "winning".
pub async fn set_if_absent_and_increment_are_linearizable(
    cache: Arc<dyn CacheBackend>,
    prefix: &str,
) {
    for round in 0..300 {
        let key = format!("{prefix}:race-{round}");
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let insert = tokio::spawn({
            let (cache, key, barrier) = (Arc::clone(&cache), key.clone(), Arc::clone(&barrier));
            async move {
                barrier.wait().await;
                cache
                    .set_bytes_if_absent(&key, b"10".to_vec(), LONG_TTL)
                    .await
            }
        });
        let increment = tokio::spawn({
            let (cache, key, barrier) = (Arc::clone(&cache), key.clone(), Arc::clone(&barrier));
            async move {
                barrier.wait().await;
                cache.increment(&key, 1, LONG_TTL).await
            }
        });
        let inserted = insert.await.unwrap();
        let counted = increment.await.unwrap();
        let stored = cache.get_bytes(&key).await;
        match (inserted, counted, stored.as_deref()) {
            (aster_forge_cache::SetIfAbsent::Claimed, Some(11), Some(b"11"))
            | (aster_forge_cache::SetIfAbsent::NotClaimed, Some(1), Some(b"1")) => {}
            outcome => panic!("round {round}: no sequential order explains {outcome:?}"),
        }
    }
}

/// `delete`, `take_bytes` and `set_bytes` racing an increment of a live counter always end as one
/// of the two sequential orders. An increment that read the counter before the write must not
/// write its sum back over it: a reset that a racing increment silently undoes is lost.
pub async fn writes_and_increment_are_linearizable(cache: Arc<dyn CacheBackend>, prefix: &str) {
    for round in 0..300 {
        let key = format!("{prefix}:delete-{round}");
        let (counted, ()) = race_with_increment(&cache, &key, |cache, key| async move {
            cache.delete(&key).await;
        })
        .await;
        match (counted, cache.get_bytes(&key).await.as_deref()) {
            (Some(3), None) | (Some(1), Some(b"1")) => {}
            outcome => panic!("delete round {round}: no sequential order explains {outcome:?}"),
        }

        let key = format!("{prefix}:take-{round}");
        let (counted, taken) = race_with_increment(&cache, &key, |cache, key| async move {
            cache.take_bytes(&key).await
        })
        .await;
        match (
            counted,
            taken.as_deref(),
            cache.get_bytes(&key).await.as_deref(),
        ) {
            (Some(3), Some(b"3"), None) | (Some(1), Some(b"2"), Some(b"1")) => {}
            outcome => panic!("take round {round}: no sequential order explains {outcome:?}"),
        }

        let key = format!("{prefix}:set-{round}");
        let (counted, ()) = race_with_increment(&cache, &key, |cache, key| async move {
            cache.set_bytes(&key, b"10".to_vec(), LONG_TTL).await;
        })
        .await;
        match (counted, cache.get_bytes(&key).await.as_deref()) {
            (Some(3), Some(b"10")) | (Some(11), Some(b"11")) => {}
            outcome => panic!("set round {round}: no sequential order explains {outcome:?}"),
        }
    }
}

/// Creates `key` at 2, then releases `write` and an increment by 1 together; returns the
/// increment's result and `write`'s.
async fn race_with_increment<W, Fut, T>(
    cache: &Arc<dyn CacheBackend>,
    key: &str,
    write: W,
) -> (Option<u64>, T)
where
    W: FnOnce(Arc<dyn CacheBackend>, String) -> Fut + Send + 'static,
    Fut: Future<Output = T> + Send,
    T: Send + 'static,
{
    assert_eq!(cache.increment(key, 2, LONG_TTL).await, Some(2));
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let writer = tokio::spawn({
        let (cache, key, barrier) = (Arc::clone(cache), key.to_owned(), Arc::clone(&barrier));
        async move {
            barrier.wait().await;
            write(cache, key).await
        }
    });
    let increment = tokio::spawn({
        let (cache, key, barrier) = (Arc::clone(cache), key.to_owned(), Arc::clone(&barrier));
        async move {
            barrier.wait().await;
            cache.increment(&key, 1, LONG_TTL).await
        }
    });
    let written = writer.await.unwrap();
    (increment.await.unwrap(), written)
}

/// Runs every scenario. `cache` builds a backend with a long default TTL, `default_ttl_cache` one
/// whose default TTL is 1 second.
pub async fn run_all<F, Fut, G, Gut>(prefix: &str, cache: F, default_ttl_cache: G)
where
    F: Fn() -> Fut,
    Fut: Future<Output = Arc<dyn CacheBackend>>,
    G: FnOnce() -> Gut,
    Gut: Future<Output = Arc<dyn CacheBackend>>,
{
    creates_adds_and_returns_the_new_value(cache().await, &format!("{prefix}:create")).await;
    zero_delta_creates_at_zero_and_reads_without_changing(cache().await, &format!("{prefix}:zero"))
        .await;
    large_deltas_and_overflow_are_rejected_without_change(
        cache().await,
        &format!("{prefix}:overflow"),
    )
    .await;
    non_integer_values_are_rejected_without_change(cache().await, &format!("{prefix}:types")).await;
    zero_ttl_retains_nothing_on_create(cache().await, &format!("{prefix}:zero-ttl")).await;
    ttl_is_set_on_create_and_never_refreshed(cache().await, &format!("{prefix}:ttl")).await;
    missing_ttl_uses_the_backend_default(default_ttl_cache().await, &format!("{prefix}:default"))
        .await;
    concurrent_increments_lose_no_update(cache().await, &format!("{prefix}:concurrency")).await;
    delete_take_and_delete_many_reset_counters(cache().await, &format!("{prefix}:interaction"))
        .await;
    set_if_absent_and_increment_are_linearizable(cache().await, &format!("{prefix}:linear")).await;
    writes_and_increment_are_linearizable(cache().await, &format!("{prefix}:writes")).await;
}
