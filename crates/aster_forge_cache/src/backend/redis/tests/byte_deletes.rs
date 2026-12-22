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
