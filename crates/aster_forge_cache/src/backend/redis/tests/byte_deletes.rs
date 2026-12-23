use super::*;

/// Poll the replay up to the driver, then let the writer run as far as it can. Without
/// ordering, the writer finishes first and the old snapshot deletes the new value.
#[tokio::test]
async fn a_snapshot_cannot_delete_a_later_write() {
    for path in ["set", "increment", "nx"] {
        let (cache, redis) = cache_with_fake_redis(60);
        cache.record_byte_deletes(&[b"slot"]);
        let (release, paused) = tokio::sync::oneshot::channel();
        *redis.delete_pause.lock().unwrap() = Some(paused);
        let mut replay = std::pin::pin!(cache.flush_byte_deletes());
        assert!(futures::poll!(&mut replay).is_pending());
        assert_eq!(redis.delete_keys_call_count(), 1);

        let mut write = std::pin::pin!(async {
            match path {
                "set" => cache.set_bytes("slot", b"1".to_vec(), None).await,
                "increment" => assert_eq!(cache.increment("slot", 1, None).await, Some(1)),
                "nx" => assert_eq!(
                    cache.set_bytes_if_absent("slot", b"1".to_vec(), None).await,
                    crate::SetIfAbsent::Claimed
                ),
                _ => unreachable!(),
            }
        });
        let waiting = futures::poll!(&mut write).is_pending();
        release.send(()).unwrap();
        replay.await;
        if waiting {
            write.await;
        }
        assert_eq!(
            redis.stored_value("slot"),
            Some(b"1".to_vec()),
            "{path}: stale DEL erased a successful write"
        );
        assert!(waiting, "{path}: the write must wait for its replay");
        assert_eq!(
            redis.delete_keys_call_count(),
            1,
            "{path}: coalesce replays"
        );
        assert!(!cache.byte_pending.contains(b"slot"));
    }
}

#[tokio::test]
async fn failed_or_cancelled_replay_releases_waiters_but_not_unconfirmed_keys() {
    for cancel in [false, true] {
        let (cache, redis) = cache_with_fake_redis(60);
        redis.insert("other", b"old");
        cache.record_byte_deletes(&[b"slot", b"other"]);
        let (release, paused) = tokio::sync::oneshot::channel();
        *redis.delete_pause.lock().unwrap() = Some(paused);
        let mut replay = Box::pin(cache.flush_byte_deletes());
        assert!(futures::poll!(&mut replay).is_pending());
        let mut write = std::pin::pin!(cache.set_bytes("slot", b"new".to_vec(), None));
        assert!(futures::poll!(&mut write).is_pending());
        assert_eq!(
            cache.get_bytes("other").await,
            None,
            "pending reads use the shadow"
        );
        assert_eq!(cache.increment("independent", 1, None).await, Some(1));
        assert_eq!(redis.delete_keys_call_count(), 1);
        if cancel {
            drop(replay);
            assert!(release.send(()).is_err(), "the driver future was dropped");
        } else {
            redis.refuse_deletes.store(true, Ordering::SeqCst);
            release.send(()).unwrap();
            replay.await;
            redis.refuse_deletes.store(false, Ordering::SeqCst);
        }
        write.await;
        assert!(!cache.byte_pending.contains(b"slot"));
        assert!(cache.byte_pending.contains(b"other"));
        assert_eq!(cache.get_bytes("slot").await, Some(b"new".to_vec()));
        assert!(!redis.contains_key("other"));
        assert_eq!(redis.delete_keys_call_count(), 2);
    }
}

#[tokio::test]
async fn a_delete_recorded_while_a_writer_waits_survives_both_completions() {
    let (cache, redis) = cache_with_fake_redis(60);
    cache.record_byte_deletes(&[b"slot"]);
    let (release, paused) = tokio::sync::oneshot::channel();
    *redis.delete_pause.lock().unwrap() = Some(paused);
    let mut replay = std::pin::pin!(cache.flush_byte_deletes());
    assert!(futures::poll!(&mut replay).is_pending());
    let mut writer = std::pin::pin!(cache.increment("slot", 1, None));
    assert!(futures::poll!(&mut writer).is_pending());
    cache.record_byte_deletes(&[b"slot"]);
    release.send(()).unwrap();
    replay.await;
    assert_eq!(writer.await, Some(1));
    assert!(cache.byte_pending.contains(b"slot"));
    assert_eq!(cache.get_bytes("slot").await, None);
    assert!(!redis.contains_key("slot"));
}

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
    // A later read triggers replay; it must not delete the counter write.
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
    let mut keys: Vec<String> = (0..BYTE_PENDING_DELETES_CAP + 5)
        .map(|index| format!("evict:{index}"))
        .collect();
    // Count the union, not the number of arguments. The previously kept key may be
    // among the new batch's survivors or among its victims.
    cache.record_byte_deletes(&[b"evict:1", b"evict:999", b"unrelated"]);
    keys.extend([String::from("evict:1"), String::from("evict:2")]);
    cache.delete_many(&keys).await;

    let evicted = recorder
        .others
        .lock()
        .unwrap()
        .iter()
        .filter(|event| **event == crate::CacheEvent::ByteDeletesEvicted)
        .count();
    assert_eq!(evicted, 6);
    assert!(!cache.byte_pending.contains(b"unrelated"));
    assert_eq!(
        cache.byte_pending.snapshot().unwrap().keys().count(),
        BYTE_PENDING_DELETES_CAP
    );
}

#[tokio::test]
async fn eviction_warnings_restart_only_after_the_backlog_drains() {
    use crate::backend::redis::byte_pending::BYTE_PENDING_DELETES_CAP;
    use aster_forge_logging::Level;
    use aster_forge_logging::test_support::CapturedLogs;

    let (cache, _) = cache_with_fake_redis(60);
    let keys: Vec<_> = (0..BYTE_PENDING_DELETES_CAP)
        .map(|i| i.to_string())
        .collect();
    let batch: Vec<_> = keys.iter().map(String::as_bytes).collect();
    let logs = CapturedLogs::new();
    logs.capture_future(async {
        cache.record_byte_deletes(&batch);
        cache.record_byte_deletes(&[b"held"]);
        let writer = cache.byte_pending.begin_write(b"held").await;
        cache.flush_byte_deletes().await;
        assert!(cache.byte_pending.contains(b"held"));
        drop(writer);
        cache.record_byte_deletes(&batch);
        cache.flush_byte_deletes().await;

        cache.record_byte_deletes(&batch);
        cache.record_byte_deletes(&[b"new"]);
        let writer = cache.byte_pending.begin_write(b"new").await;
        cache.flush_byte_deletes().await;
        cache.byte_pending.written(b"new", writer);
        cache.record_byte_deletes(&batch);
        cache.record_byte_deletes(&[b"again"]);
    })
    .await;
    let levels: Vec<_> = logs
        .events()
        .into_iter()
        .filter(|event| event.message.starts_with("redis cache byte deletes"))
        .map(|event| event.level)
        .collect();
    assert_eq!(
        levels,
        [
            Level::Warn,
            Level::Debug,
            Level::Info,
            Level::Warn,
            Level::Info,
            Level::Warn
        ]
    );
}

#[tokio::test]
async fn a_large_repeated_batch_fits_without_evicting_other_keys() {
    use crate::backend::redis::byte_pending::BYTE_PENDING_DELETES_CAP;

    let (cache, redis) = cache_with_fake_redis(60);
    redis.refuse_deletes.store(true, Ordering::SeqCst);
    cache.delete("older").await;
    let keys = vec![String::from("one"); BYTE_PENDING_DELETES_CAP + 1];
    cache.delete_many(&keys).await;
    assert!(cache.byte_pending.contains(b"older"));
    assert!(cache.byte_pending.contains(b"one"));
    assert_eq!(cache.byte_pending.snapshot().unwrap().keys().count(), 2);
}

/// The first NX has committed but its reply has not arrived. The local claim must
/// prevent a second winner without a second NX or a second replay of the pinned key.
#[tokio::test]
async fn concurrent_claims_on_a_pending_delete_have_one_winner() {
    let (cache, redis) = cache_with_fake_redis(60);
    redis.refuse_deletes.store(true, Ordering::SeqCst);
    cache.delete("slot").await;
    assert!(cache.byte_pending.contains(b"slot"));
    let (release, paused) = tokio::sync::oneshot::channel();
    *redis.nx_reply_pause.lock().unwrap() = Some(paused);
    let mut first = std::pin::pin!(cache.set_bytes_if_absent("slot", b"first".to_vec(), Some(60)));
    assert!(futures::poll!(&mut first).is_pending());
    assert_eq!(redis.stored_value("slot"), Some(b"first".to_vec()));

    let second = cache
        .set_bytes_if_absent("slot", b"second".to_vec(), Some(60))
        .await;
    assert_eq!(second, crate::SetIfAbsent::NotClaimed);
    assert_eq!(redis.set_nx_call_count(), 1);
    assert_eq!(redis.delete_keys_call_count(), 1);
    release.send(()).unwrap();
    assert_eq!(first.await, crate::SetIfAbsent::Claimed);
    assert!(!cache.byte_pending.contains(b"slot"));
    assert_eq!(cache.get_bytes("slot").await, Some(b"first".to_vec()));
}

/// A replay requested during an NX miss skips the pinned key. The claimant releases the pin,
/// completes the deferred replay and retries once instead of answering `NotClaimed`.
#[tokio::test]
async fn a_replay_between_nx_miss_and_recheck_retries_the_claim() {
    let (cache, redis) = cache_with_fake_redis(60);
    redis.insert("slot", b"old");
    redis.refuse_deletes.store(true, Ordering::SeqCst);
    cache.delete("slot").await;
    assert!(cache.byte_pending.contains(b"slot"));
    let (release, paused) = tokio::sync::oneshot::channel();
    *redis.nx_reply_pause.lock().unwrap() = Some(paused);
    let mut claim = std::pin::pin!(cache.set_bytes_if_absent("slot", b"new".to_vec(), Some(60)));
    assert!(futures::poll!(&mut claim).is_pending());
    assert_eq!(redis.set_nx_call_count(), 1);
    redis.refuse_deletes.store(false, Ordering::SeqCst);
    cache.flush_byte_deletes().await;
    assert_eq!(redis.stored_value("slot"), Some(b"old".to_vec()));
    assert_eq!(redis.delete_keys_call_count(), 1, "pinned during NX");
    release.send(()).unwrap();
    assert_eq!(claim.await, crate::SetIfAbsent::Claimed);
    assert_eq!(redis.set_nx_call_count(), 2, "exactly one retry");
    assert_eq!(redis.delete_keys_call_count(), 2, "one deferred replay");
    assert_eq!(cache.get_bytes("slot").await, Some(b"new".to_vec()));
    assert_eq!(redis.stored_value("slot"), Some(b"new".to_vec()));
}
