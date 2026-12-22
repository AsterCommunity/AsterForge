/// The interleaving a stress test cannot reliably hit: an increment creates the counter after
/// `set_bytes_if_absent` reserved the key but before it published. The insert must lose (as if
/// the increment ran first) instead of overwriting the counter.
#[tokio::test]
async fn increment_between_reserve_and_publish_wins_over_the_insert() {
    let cache = MemoryCache::new(60, crate::CacheMetrics::disabled());
    let guard = cache
        .reserve_absent("key", Some(60))
        .await
        .expect("an absent key can be reserved");
    assert_eq!(cache.increment("key", 1, Some(60)).await, Some(1));
    assert_eq!(
        cache
            .publish_reserved("key", b"10".to_vec(), Some(60), guard)
            .await,
        SetIfAbsent::NotClaimed
    );
    assert_eq!(cache.get_bytes("key").await, Some(b"1".to_vec()));
    assert_eq!(cache.increment("key", 1, Some(60)).await, Some(2));
    // The losing insert released its reservation: once the counter is gone the key is free.
    cache.delete("key").await;
    assert_eq!(
        cache
            .set_bytes_if_absent("key", b"10".to_vec(), Some(60))
            .await,
        SetIfAbsent::Claimed
    );
    assert_eq!(cache.increment("key", 1, Some(60)).await, Some(11));
}

/// A write that waits on the per-key compute lock longer than its TTL is still live once
/// written: its expiry is taken under the lock, not when the call started waiting.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ttl_starts_after_the_key_lock_is_taken() {
    let cache = Arc::new(MemoryCache::new(60, crate::CacheMetrics::disabled()));
    for (key, conditional) in [("set", false), ("if-absent", true)] {
        let (locked_tx, locked_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let holder = tokio::spawn({
            let cache = Arc::clone(&cache);
            async move {
                cache
                    .cache
                    .entry(key.to_string())
                    .and_compute_with(|_| async move {
                        locked_tx.send(()).unwrap();
                        release_rx.await.unwrap();
                        moka::ops::compute::Op::Nop
                    })
                    .await;
            }
        });
        locked_rx.await.unwrap();
        let writer = tokio::spawn({
            let cache = Arc::clone(&cache);
            async move {
                if conditional {
                    assert_eq!(
                        cache
                            .set_bytes_if_absent(key, b"value".to_vec(), Some(1))
                            .await,
                        SetIfAbsent::Claimed
                    );
                } else {
                    cache.set_bytes(key, b"value".to_vec(), Some(1)).await;
                }
            }
        });
        // Longer than the 1-second TTL, while the writer waits on the held key lock.
        tokio::time::sleep(Duration::from_millis(1_300)).await;
        release_tx.send(()).unwrap();
        holder.await.unwrap();
        writer.await.unwrap();
        assert_eq!(cache.get_bytes(key).await, Some(b"value".to_vec()), "{key}");
    }
}

use super::{CacheBackend, MemoryCache, entry_weight};
use crate::SetIfAbsent;
use crate::backend::reservation::Reservation;
use std::sync::Arc;
use std::time::Duration;

#[test]
fn entry_weight_counts_key_and_value_bytes() {
    assert_eq!(entry_weight(3, 5), 8);
}

#[test]
fn entry_weight_saturates_at_u32_max() {
    assert_eq!(entry_weight(usize::MAX, usize::MAX), u32::MAX);
}

#[tokio::test]
async fn set_bytes_if_absent_allows_one_concurrent_insert() {
    let cache = Arc::new(MemoryCache::new(60, crate::CacheMetrics::disabled()));
    let mut tasks = Vec::new();
    for _ in 0..16 {
        let cache = cache.clone();
        tasks.push(tokio::spawn(async move {
            cache
                .set_bytes_if_absent("nonce", Vec::new(), Some(60))
                .await
        }));
    }

    let successes = futures::future::join_all(tasks)
        .await
        .into_iter()
        .map(|result| result.expect("reservation task should not panic"))
        .filter(|inserted| *inserted == SetIfAbsent::Claimed)
        .count();

    assert_eq!(successes, 1);
}

#[tokio::test]
async fn set_bytes_if_absent_keeps_reservation_after_successful_insert() {
    let cache = MemoryCache::new(60, crate::CacheMetrics::disabled());

    assert_eq!(
        cache
            .set_bytes_if_absent("nonce", b"claimed".to_vec(), Some(60))
            .await,
        SetIfAbsent::Claimed
    );

    // The committed reservation outlives the call, co-living with the value.
    assert_eq!(
        cache.reservations.reserve("nonce", Some(60)),
        Reservation::Refused
    );
}

#[tokio::test]
async fn set_bytes_if_absent_takes_no_reservation_when_value_is_already_visible() {
    let cache = MemoryCache::new(60, crate::CacheMetrics::disabled());
    cache.set_bytes("nonce", b"plain".to_vec(), Some(60)).await;

    assert_eq!(
        cache
            .set_bytes_if_absent("nonce", b"claimed".to_vec(), Some(60))
            .await,
        SetIfAbsent::NotClaimed
    );

    // The first visibility check lost before reserving, so the key stays
    // reservable. The lose-after-reserving path releases its reservation via
    // ReservationGuard (unit-tested in the reservation module).
    assert_eq!(
        cache.reservations.reserve("nonce", Some(60)),
        Reservation::Reserved
    );
}

#[tokio::test]
async fn set_bytes_if_absent_respects_existing_set_value() {
    let cache = MemoryCache::new(60, crate::CacheMetrics::disabled());

    cache.set_bytes("nonce", b"first".to_vec(), Some(60)).await;

    assert_eq!(
        cache
            .set_bytes_if_absent("nonce", b"second".to_vec(), Some(60))
            .await,
        SetIfAbsent::NotClaimed
    );
    assert_eq!(cache.get_bytes("nonce").await, Some(b"first".to_vec()));
}

#[tokio::test]
async fn set_bytes_respects_entry_ttl() {
    let cache = MemoryCache::new(60, crate::CacheMetrics::disabled());

    cache.set_bytes("short", b"value".to_vec(), Some(0)).await;

    assert_eq!(cache.get_bytes("short").await, None);
}

#[test]
fn expiry_derives_duration_from_absolute_expires_at() {
    use moka::Expiry;

    let expiry = super::MemoryCacheExpiry;
    let value = super::MemoryCacheValue::new(b"value".to_vec(), 60);
    let zero_ttl = super::MemoryCacheValue::new(b"value".to_vec(), 0);
    // moka passes its insertion instant, which always follows value construction.
    let created_at = std::time::Instant::now();

    let ttl = expiry
        .expire_after_create(&"key".to_string(), &value, created_at)
        .expect("entry should carry an expiration");
    assert!(ttl > Duration::from_secs(59) && ttl <= Duration::from_mins(1));

    // A zero-TTL value is already expired at insertion, so no lifetime remains.
    assert_eq!(
        expiry.expire_after_create(&"key".to_string(), &zero_ttl, created_at),
        Some(Duration::ZERO)
    );
}

/// Polls until `key` is gone, within a bounded deadline, so expiry waits observe the
/// transition instead of sleeping a guessed duration on the real moka clock.
async fn wait_until_gone(cache: &MemoryCache, key: &str) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while cache.get_bytes(key).await.is_some() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{key} did not expire before the deadline"));
}

#[tokio::test]
async fn per_entry_ttl_outlives_shorter_default_ttl() {
    let cache = MemoryCache::new(1, crate::CacheMetrics::disabled());
    cache.set_bytes("default", b"default".to_vec(), None).await;
    cache.set_bytes("long", b"long".to_vec(), Some(2)).await;

    // The M1 bug: a builder-level time_to_live evicted "long" at the 1s default even
    // though its per-entry TTL is 2s.
    wait_until_gone(&cache, "default").await;
    assert_eq!(cache.get_bytes("default").await, None);
    assert_eq!(cache.get_bytes("long").await, Some(b"long".to_vec()));

    wait_until_gone(&cache, "long").await;
    assert_eq!(cache.get_bytes("long").await, None);
}

#[tokio::test]
async fn zero_default_ttl_still_stores_explicit_entry_ttl() {
    let cache = MemoryCache::new(0, crate::CacheMetrics::disabled());

    cache
        .set_bytes("explicit", b"value".to_vec(), Some(60))
        .await;
    cache.set_bytes("implicit", b"value".to_vec(), None).await;

    // Before per-entry expiry, time_to_live(0) made the whole cache write-only.
    assert_eq!(cache.get_bytes("explicit").await, Some(b"value".to_vec()));
    assert_eq!(cache.get_bytes("implicit").await, None);
}

#[tokio::test]
async fn set_bytes_if_absent_can_replace_expired_entry() {
    let cache = MemoryCache::new(60, crate::CacheMetrics::disabled());

    cache.set_bytes("nonce", b"expired".to_vec(), Some(0)).await;

    assert_eq!(
        cache
            .set_bytes_if_absent("nonce", b"fresh".to_vec(), Some(60))
            .await,
        SetIfAbsent::Claimed
    );
    assert_eq!(cache.get_bytes("nonce").await, Some(b"fresh".to_vec()));
}

#[tokio::test]
async fn take_bytes_consumes_existing_entry_once() {
    let cache = MemoryCache::new(60, crate::CacheMetrics::disabled());

    cache
        .set_bytes("challenge", b"value".to_vec(), Some(60))
        .await;

    assert_eq!(cache.take_bytes("challenge").await, Some(b"value".to_vec()));
    assert_eq!(cache.take_bytes("challenge").await, None);
    assert_eq!(cache.get_bytes("challenge").await, None);
}

#[tokio::test]
async fn take_bytes_returns_none_for_missing_or_expired_entry() {
    let cache = MemoryCache::new(60, crate::CacheMetrics::disabled());

    assert_eq!(cache.take_bytes("missing").await, None);
    cache.set_bytes("expired", b"value".to_vec(), Some(0)).await;

    assert_eq!(cache.take_bytes("expired").await, None);
    assert_eq!(cache.get_bytes("expired").await, None);
}

#[tokio::test]
async fn take_bytes_allows_one_concurrent_consumer() {
    let cache = Arc::new(MemoryCache::new(60, crate::CacheMetrics::disabled()));
    cache
        .set_bytes("challenge", b"value".to_vec(), Some(60))
        .await;
    let mut tasks = Vec::new();
    for _ in 0..16 {
        let cache = cache.clone();
        tasks.push(tokio::spawn(
            async move { cache.take_bytes("challenge").await },
        ));
    }

    let values = futures::future::join_all(tasks)
        .await
        .into_iter()
        .map(|result| result.expect("take task should not panic"))
        .collect::<Vec<_>>();

    assert_eq!(
        values
            .iter()
            .filter(|value| value.as_deref() == Some(b"value".as_slice()))
            .count(),
        1
    );
    assert_eq!(values.iter().filter(|value| value.is_none()).count(), 15);
}

#[tokio::test]
async fn delete_many_removes_only_requested_entries() {
    let cache = MemoryCache::new(60, crate::CacheMetrics::disabled());
    cache.set_bytes("remove:1", b"one".to_vec(), Some(60)).await;
    cache.set_bytes("remove:2", b"two".to_vec(), Some(60)).await;
    cache.set_bytes("keep", b"keep".to_vec(), Some(60)).await;

    cache
        .delete_many(&[
            "remove:1".to_string(),
            "remove:2".to_string(),
            "remove:2".to_string(),
            "missing".to_string(),
        ])
        .await;
    cache.delete_many(&[]).await;

    assert_eq!(cache.get_bytes("remove:1").await, None);
    assert_eq!(cache.get_bytes("remove:2").await, None);
    assert_eq!(cache.get_bytes("keep").await, Some(b"keep".to_vec()));
}

fn gcra_limit(period: Duration, burst: u32) -> crate::GcraLimit {
    crate::GcraLimit::new(period, std::num::NonZeroU32::new(burst).unwrap()).unwrap()
}

const T0: u64 = 1_800_000_000_000_000;

/// Review regression (round 4 minors 4–6, round 3): the byte API cannot reach a bucket.
/// Writing, reading, taking, deleting or invalidating the same name leaves a spent bucket
/// spent, and a bucket never appears through `get_bytes`.
#[tokio::test]
async fn gcra_buckets_are_out_of_reach_of_the_byte_api() {
    let cache = MemoryCache::new(3_600, crate::CacheMetrics::disabled());
    let clock = crate::rate::gcra::tests::manual_clock(T0);
    let limit = gcra_limit(Duration::from_mins(1), 1);
    let ready =
        crate::rate::limiter::tests::gcra_ready(crate::RedisEvictionPolicy::RequireNoEviction);
    let acquire =
        || cache.gcra_acquire(&ready, "bucket", limit, &clock, crate::GcraFallback::Refuse);
    assert!(acquire().await.unwrap().is_allowed());
    assert_eq!(
        cache.get_bytes("bucket").await,
        None,
        "invisible to the byte API"
    );
    cache.set_bytes("bucket", b"0".to_vec(), Some(60)).await;
    assert_eq!(
        cache
            .set_bytes_if_absent("other", b"0".to_vec(), Some(60))
            .await,
        SetIfAbsent::Claimed
    );
    assert_eq!(cache.take_bytes("bucket").await, Some(b"0".to_vec()));
    cache.set_bytes("bucket", b"1".to_vec(), Some(60)).await;
    cache.delete("bucket").await;
    cache.delete_many(&["bucket".to_string()]).await;
    cache
        .invalidate_group(&crate::CacheGroup::new("bucket"))
        .await;
    assert_eq!(cache.increment("bucket", 1, Some(60)).await, Some(1));
    let after = acquire().await.unwrap();
    assert_eq!(
        after.decision(),
        crate::GcraDecision::Limited {
            retry_after: Duration::from_mins(1)
        },
        "the bucket stayed spent"
    );
    assert_eq!(after.source(), crate::GcraSource::Backend);
}

/// The capacity set at construction applies; the default is documented elsewhere.
#[tokio::test]
async fn gcra_capacity_is_set_at_construction() {
    let cache = MemoryCache::new(3_600, crate::CacheMetrics::disabled())
        .with_gcra_capacity(std::num::NonZeroUsize::new(2).unwrap());
    let clock = crate::rate::gcra::tests::manual_clock(T0);
    let limit = gcra_limit(Duration::from_mins(1), 1);
    for key in ["a", "b"] {
        assert!(
            cache
                .gcra_acquire(
                    &crate::rate::limiter::tests::gcra_ready(
                        crate::RedisEvictionPolicy::RequireNoEviction
                    ),
                    key,
                    limit,
                    &clock,
                    crate::GcraFallback::Local
                )
                .await
                .unwrap()
                .is_allowed()
        );
    }
    assert_eq!(
        cache
            .gcra_acquire(
                &crate::rate::limiter::tests::gcra_ready(
                    crate::RedisEvictionPolicy::RequireNoEviction
                ),
                "c",
                limit,
                &clock,
                crate::GcraFallback::Local
            )
            .await
            .unwrap()
            .decision(),
        crate::GcraDecision::Refused {
            reason: crate::GcraRefusal::CapacityExhausted
        }
    );
}

/// `set_bytes` replaces a claimed value unconditionally, so the old committed reservation is
/// stale: it must not keep refusing `set_bytes_if_absent` until its old TTL passes.
#[tokio::test]
async fn set_bytes_clears_a_committed_reservation() {
    let cache = MemoryCache::new(60, crate::CacheMetrics::disabled());
    assert_eq!(
        cache
            .set_bytes_if_absent("slot", b"first".to_vec(), Some(60))
            .await,
        SetIfAbsent::Claimed
    );
    assert_eq!(
        cache.reservations.reserve("slot", Some(60)),
        Reservation::Refused,
        "the claim committed a reservation"
    );

    cache.set_bytes("slot", b"second".to_vec(), Some(60)).await;

    assert_eq!(
        cache.reservations.reserve("slot", Some(60)),
        Reservation::Reserved,
        "overwriting the value cleared its reservation"
    );
}
