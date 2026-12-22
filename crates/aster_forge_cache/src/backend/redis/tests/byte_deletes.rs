use super::*;

#[tokio::test]
async fn a_byte_delete_redis_never_ran_stays_hidden_until_the_replay() {
    // The value sits in Redis only: no local shadow exists to confuse the observation.
    let (cache, redis) = cache_with_fake_redis(60);
    redis.insert("session", b"live");

    // Every `DEL` is refused, so the delete neither lands on Redis nor can the flush replay
    // it. The key is recorded as kept.
    redis.refuse_deletes.store(true, Ordering::SeqCst);
    cache.delete("session").await;
    assert!(redis.contains_key("session"));

    // While the delete is pending, this instance must not read Redis for the key: Redis holds
    // exactly the value the delete should have hidden. The local shadow only.
    assert_eq!(cache.get_bytes("session").await, None);
    assert_eq!(
        redis.get_call_count(),
        0,
        "a pending delete hides the Redis read"
    );

    // Redis accepts `DEL` again: the next read's replay lands, and the gap closes.
    redis.refuse_deletes.store(false, Ordering::SeqCst);
    assert_eq!(cache.get_bytes("session").await, None);
    assert_eq!(
        redis.get_call_count(),
        1,
        "the read after a successful replay"
    );
    assert!(!redis.contains_key("session"));
}

#[tokio::test]
async fn a_refused_take_is_replayed_the_same_way() {
    let (cache, redis) = cache_with_fake_redis(60);
    redis.insert("ticket", b"live");

    redis.refuse_deletes.store(true, Ordering::SeqCst);
    assert_eq!(cache.take_bytes("ticket").await, None);
    assert!(redis.contains_key("ticket"), "the take did not land");

    redis.refuse_deletes.store(false, Ordering::SeqCst);
    assert_eq!(cache.take_bytes("ticket").await, None);
    assert!(!redis.contains_key("ticket"));
}

#[tokio::test]
async fn a_write_after_a_failed_delete_cancels_the_pending_replay() {
    // A kept delete means "this key must not exist"; a later successful write of the same key
    // is newer and must survive the replay — otherwise the flush would hide what the product
    // explicitly wrote.
    let (cache, redis) = cache_with_fake_redis(60);
    redis.insert("doc", b"v1");

    redis.refuse_deletes.store(true, Ordering::SeqCst);
    cache.delete("doc").await;

    cache.set_bytes("doc", b"v2".to_vec(), Some(60)).await;
    redis.refuse_deletes.store(false, Ordering::SeqCst);

    assert_eq!(cache.get_bytes("doc").await, Some(b"v2".to_vec()));
    assert!(
        redis.contains_key("doc"),
        "the replay must not delete the write"
    );
}

#[tokio::test]
async fn an_increment_after_a_failed_delete_cancels_the_pending_replay() {
    // A successful increment is a newer write of the same key: its counter must survive the
    // replay of an earlier kept delete, which otherwise lands after the write and clears it.
    let (cache, redis) = cache_with_fake_redis(60);
    redis.insert("attempts", b"1");

    redis.refuse_deletes.store(true, Ordering::SeqCst);
    cache.delete("attempts").await;
    assert_eq!(cache.increment("attempts", 1, Some(60)).await, Some(2));

    redis.refuse_deletes.store(false, Ordering::SeqCst);
    // Any later byte operation flushes kept deletes; it must not delete the counter write.
    assert_eq!(
        cache.get_bytes("attempts").await,
        Some(b"2".to_vec()),
        "the replay must not delete the counter"
    );
    assert!(redis.contains_key("attempts"));
}

#[tokio::test]
async fn a_rejected_increment_keeps_the_pending_replay() {
    // A nil reply (a rejected value) wrote nothing, so an older kept delete still applies.
    let (cache, redis) = cache_with_fake_redis(60);
    redis.insert("broken", b"not a number");

    redis.refuse_deletes.store(true, Ordering::SeqCst);
    cache.delete("broken").await;
    assert_eq!(cache.increment("broken", 1, Some(60)).await, None);

    redis.refuse_deletes.store(false, Ordering::SeqCst);
    assert_eq!(cache.get_bytes("broken").await, None);
    assert!(!redis.contains_key("broken"));
}

#[tokio::test]
async fn a_claim_after_a_failed_delete_cancels_the_pending_replay() {
    let (cache, redis) = cache_with_fake_redis(60);

    redis.refuse_deletes.store(true, Ordering::SeqCst);
    cache.delete("slot").await;

    assert_eq!(
        cache
            .set_bytes_if_absent("slot", b"new".to_vec(), Some(60))
            .await,
        crate::SetIfAbsent::Claimed
    );
    redis.refuse_deletes.store(false, Ordering::SeqCst);

    assert_eq!(cache.get_bytes("slot").await, Some(b"new".to_vec()));
    assert!(redis.contains_key("slot"));
}

/// Each successful write cancels only deletes recorded before it began: one recorded while the
/// write is in flight is newer and stays pending, so its replay still hides the value.
#[tokio::test]
async fn a_write_does_not_cancel_a_delete_recorded_while_it_was_in_flight() {
    for path in ["set", "set_if_absent", "increment"] {
        let redis = Arc::new(FakeRedisClient::default());
        let cache = Arc::new(RedisCacheInner::new(
            redis.clone(),
            60,
            crate::CacheMetrics::disabled(),
        ));
        let key = format!("race:{path}");
        let key_bytes = key.as_bytes().to_vec();
        let weak = Arc::downgrade(&cache);
        let recorded = Arc::new(AtomicBool::new(false));
        *redis
            .write_hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Box::new(move || {
            if !recorded.swap(true, Ordering::SeqCst)
                && let Some(cache) = weak.upgrade()
            {
                // Stands for a delete that failed while this write was awaiting its reply.
                cache.record_byte_deletes(&[key_bytes.as_slice()]);
            }
        }));
        match path {
            "set" => cache.set_bytes(&key, b"v".to_vec(), Some(60)).await,
            "set_if_absent" => assert_eq!(
                cache
                    .set_bytes_if_absent(&key, b"v".to_vec(), Some(60))
                    .await,
                crate::SetIfAbsent::Claimed
            ),
            "increment" => assert_eq!(cache.increment(&key, 1, Some(60)).await, Some(1)),
            other => panic!("unknown path {other}"),
        }
        assert!(
            cache.byte_pending.contains(key.as_bytes()),
            "{path}: the in-flight delete must stay pending"
        );
        *redis
            .write_hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        redis.refuse_deletes.store(true, Ordering::SeqCst);
        assert_eq!(
            cache.get_bytes(&key).await,
            None,
            "{path}: the pending delete must hide the write until its replay lands"
        );
    }
}

/// A pending delete of this key whose replay lands before the claim: Redis is not asked about
/// the old value, and the claim writes the new value and cancels the kept delete.
#[tokio::test]
async fn a_claim_after_redis_recovers_replays_the_delete_before_deciding() {
    let (cache, redis) = cache_with_fake_redis(60);
    redis.insert("slot", b"old");

    redis.set_fail_operations(Faults::Injected);
    cache.delete("slot").await;
    assert!(cache.byte_pending.contains(b"slot"));
    redis.set_fail_operations(Faults::Cleared);
    close_fallback_circuit(&cache);

    assert_eq!(
        cache
            .set_bytes_if_absent("slot", b"new".to_vec(), Some(60))
            .await,
        crate::SetIfAbsent::Claimed
    );
    assert_eq!(redis.stored_value("slot"), Some(b"new".to_vec()));
    assert!(
        !cache.byte_pending.contains(b"slot"),
        "the replayed delete was settled before the claim"
    );
}

/// The old Redis value a kept delete should have hidden must not answer `NotClaimed`, on either
/// the zero-TTL or the non-zero-TTL path.
#[tokio::test]
async fn a_stale_redis_value_does_not_answer_not_claimed_for_a_pending_delete() {
    for ttl in [Some(0), Some(60)] {
        let (cache, redis) = cache_with_fake_redis(60);
        redis.insert("slot", b"old");
        redis.refuse_deletes.store(true, Ordering::SeqCst);
        cache.delete("slot").await;
        assert!(cache.byte_pending.contains(b"slot"));

        assert_eq!(
            cache
                .set_bytes_if_absent("slot", b"new".to_vec(), ttl)
                .await,
            crate::SetIfAbsent::Claimed,
            "{ttl:?}: the stale value must not answer NotClaimed"
        );
        if ttl == Some(0) {
            // Zero TTL retains nothing, and the old Redis value stays hidden while pending.
            assert_eq!(cache.get_bytes("slot").await, None);
        } else {
            // The local claim serves this instance while the delete stays pending.
            assert_eq!(cache.get_bytes("slot").await, Some(b"new".to_vec()));
            assert_eq!(redis.stored_value("slot"), Some(b"old".to_vec()));
        }
    }
}

/// A live local shadow is the value this instance sees while a delete is pending, so a claim
/// must be refused rather than writing to Redis.
#[tokio::test]
async fn a_local_shadow_value_answers_not_claimed_while_the_delete_is_pending() {
    for ttl in [Some(0), Some(60)] {
        let (cache, redis) = cache_with_fake_redis(60);
        redis.set_fail_operations(Faults::Injected);
        cache.delete("slot").await;
        cache.set_bytes("slot", b"local".to_vec(), Some(60)).await;
        assert!(cache.byte_pending.contains(b"slot"));
        assert_eq!(cache.get_bytes("slot").await, Some(b"local".to_vec()));
        redis.set_fail_operations(Faults::Cleared);
        close_fallback_circuit(&cache);
        redis.refuse_deletes.store(true, Ordering::SeqCst);

        assert_eq!(
            cache
                .set_bytes_if_absent("slot", b"new".to_vec(), ttl)
                .await,
            crate::SetIfAbsent::NotClaimed,
            "{ttl:?}"
        );
        assert!(
            !redis.contains_key("slot"),
            "{ttl:?}: nothing written to redis"
        );
    }
}

/// An empty pending set never sends an argument-less `DEL` to Redis; a non-empty one replays.
#[tokio::test]
async fn an_empty_pending_set_sends_no_delete_command() {
    let (cache, redis) = cache_with_fake_redis(60);
    cache.flush_byte_deletes().await;
    assert_eq!(
        redis.delete_keys_call_count(),
        0,
        "an empty snapshot must not send DEL"
    );

    redis.refuse_deletes.store(true, Ordering::SeqCst);
    cache.delete("kept").await;
    redis.refuse_deletes.store(false, Ordering::SeqCst);
    cache.flush_byte_deletes().await;
    assert_eq!(
        redis.delete_keys_call_count(),
        1,
        "the kept delete is replayed once"
    );
}

/// Every key a batch evicts past the bound is counted, not one per batch.
#[tokio::test]
async fn a_batch_eviction_counts_every_evicted_key() {
    use crate::backend::redis::byte_pending::BYTE_PENDING_DELETES_CAP;
    use crate::rate::gcra::tests::CountingRecorder;

    let redis = Arc::new(FakeRedisClient::default());
    let recorder = Arc::new(CountingRecorder::default());
    let cache = RedisCacheInner::new(
        redis.clone(),
        60,
        crate::CacheMetrics::new(recorder.clone()),
    );
    redis.refuse_deletes.store(true, Ordering::SeqCst);
    let keys: Vec<String> = (0..BYTE_PENDING_DELETES_CAP + 5)
        .map(|index| format!("evict:{index}"))
        .collect();
    cache.delete_many(&keys).await;

    let evicted = recorder
        .others
        .lock()
        .unwrap()
        .iter()
        .filter(|event| **event == crate::CacheEvent::ByteDeletesEvicted)
        .count();
    assert_eq!(evicted, 5);
}

/// Two concurrent claims on a key with a kept delete (Redis empty, local empty) have one
/// winner. The fake Redis inserts the winner's value and blocks in `write_hook` until the
/// other request has finished deciding, fixing the interleaving: before the local claim came
/// first, the loser saw `set_nx_ex` miss and also returned `Claimed`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_claims_on_a_pending_delete_have_one_winner() {
    use std::sync::{Condvar, Mutex};

    let (cache, redis) = cache_with_fake_redis(60);
    let cache = Arc::new(cache);
    redis.refuse_deletes.store(true, Ordering::SeqCst);
    cache.delete("slot").await;
    assert!(cache.byte_pending.contains(b"slot"));

    let decided = Arc::new((Mutex::new(false), Condvar::new()));
    let hook_decided = Arc::clone(&decided);
    *redis
        .write_hook
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Box::new(move || {
        let (lock, condvar) = &*hook_decided;
        let mut finished = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while !*finished {
            finished = condvar
                .wait(finished)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }));

    let first = {
        let cache = Arc::clone(&cache);
        let decided = Arc::clone(&decided);
        tokio::spawn(async move {
            let result = cache
                .set_bytes_if_absent("slot", b"first".to_vec(), Some(60))
                .await;
            let (lock, condvar) = &*decided;
            *lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
            condvar.notify_all();
            result
        })
    };
    let second = {
        let cache = Arc::clone(&cache);
        let decided = Arc::clone(&decided);
        tokio::spawn(async move {
            let result = cache
                .set_bytes_if_absent("slot", b"second".to_vec(), Some(60))
                .await;
            let (lock, condvar) = &*decided;
            *lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
            condvar.notify_all();
            result
        })
    };
    let first = tokio::time::timeout(std::time::Duration::from_secs(5), first)
        .await
        .expect("first finishes")
        .expect("first task");
    let second = tokio::time::timeout(std::time::Duration::from_secs(5), second)
        .await
        .expect("second finishes")
        .expect("second task");
    *redis
        .write_hook
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;

    let claimed = [first, second]
        .into_iter()
        .filter(|result| *result == crate::SetIfAbsent::Claimed)
        .count();
    assert_eq!(claimed, 1, "first={first:?} second={second:?}");
}

/// A replay that settles the kept delete between the Redis NX miss and the pending re-check
/// leaves the key free; the claim retries and wins instead of answering `NotClaimed`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replay_between_nx_miss_and_recheck_retries_the_claim() {
    use std::sync::{Barrier, Condvar, Mutex};

    let (cache, redis) = cache_with_fake_redis(60);
    let cache = Arc::new(cache);
    redis.insert("slot", b"old");
    redis.refuse_deletes.store(true, Ordering::SeqCst);
    cache.delete("slot").await;
    assert!(cache.byte_pending.contains(b"slot"));

    let replay_started = Arc::new(Barrier::new(2));
    let replay_done = Arc::new((Mutex::new(false), Condvar::new()));
    let hook_redis = Arc::clone(&redis);
    let hook_started = Arc::clone(&replay_started);
    let hook_done = Arc::clone(&replay_done);
    *redis
        .set_nx_miss_hook
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Box::new(move || {
        hook_redis.refuse_deletes.store(false, Ordering::SeqCst);
        hook_started.wait();
        let (lock, condvar) = &*hook_done;
        let mut finished = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while !*finished {
            finished = condvar
                .wait(finished)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }));

    let flusher_cache = Arc::clone(&cache);
    let flush_started = Arc::clone(&replay_started);
    let flush_done = Arc::clone(&replay_done);
    let flusher = tokio::spawn(async move {
        flush_started.wait();
        flusher_cache.flush_byte_deletes().await;
        let (lock, condvar) = &*flush_done;
        *lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
        condvar.notify_all();
    });

    let claimant = Arc::clone(&cache);
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        tokio::spawn(async move {
            claimant
                .set_bytes_if_absent("slot", b"new".to_vec(), Some(60))
                .await
        }),
    )
    .await
    .expect("claim finishes")
    .expect("claim task");
    tokio::time::timeout(std::time::Duration::from_secs(5), flusher)
        .await
        .expect("flusher finishes")
        .expect("flusher task");
    *redis
        .set_nx_miss_hook
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;

    assert_eq!(
        result,
        crate::SetIfAbsent::Claimed,
        "the replay freed the key, so the retry claims it"
    );
    assert_eq!(cache.get_bytes("slot").await, Some(b"new".to_vec()));
    assert_eq!(redis.stored_value("slot"), Some(b"new".to_vec()));
}
