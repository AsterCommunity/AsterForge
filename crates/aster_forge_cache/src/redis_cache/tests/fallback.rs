use super::*;

#[tokio::test]
async fn fallback_set_and_get_round_trip_while_circuit_is_open() {
    let (cache, redis) = cache_with_fake_redis(60);
    open_fallback_circuit(&cache);

    cache.set_bytes("ticket", b"local".to_vec(), Some(60)).await;

    assert_eq!(cache.get_bytes("ticket").await, Some(b"local".to_vec()));
    assert_eq!(
        redis.set_call_count(),
        0,
        "circuit-open set should skip Redis"
    );
    assert_eq!(
        redis.get_call_count(),
        0,
        "circuit-open get should skip Redis"
    );
}

#[tokio::test]
async fn failed_redis_set_stores_value_in_local_fallback() {
    let (cache, redis) = cache_with_fake_redis(60);
    redis.set_fail_operations(true);

    cache
        .set_bytes("session", b"fallback".to_vec(), Some(60))
        .await;

    assert_eq!(redis.set_call_count(), 1);
    assert_eq!(cache.get_bytes("session").await, Some(b"fallback".to_vec()));
    assert_eq!(
        redis.get_call_count(),
        0,
        "first failed set opens the circuit, so later get should skip Redis"
    );
}

#[tokio::test]
async fn redis_miss_does_not_return_stale_local_value_when_redis_is_available() {
    let (cache, redis) = cache_with_fake_redis(60);
    open_fallback_circuit(&cache);
    cache
        .set_bytes("snapshot", b"stale-local".to_vec(), Some(60))
        .await;
    redis.set_fail_operations(false);
    cache.availability.mark_success(cache.availability.epoch());

    assert_eq!(cache.get_bytes("snapshot").await, None);
    assert_eq!(redis.get_call_count(), 1);
}

#[tokio::test]
async fn successful_redis_get_clears_local_shadow_so_it_cannot_resurrect() {
    let (cache, redis) = cache_with_fake_redis(60);
    // Outage: the write lands only in the local fallback.
    open_fallback_circuit(&cache);
    cache
        .set_bytes("snapshot", b"local-only".to_vec(), Some(60))
        .await;
    redis.set_fail_operations(false);
    cache.availability.mark_success(cache.availability.epoch());

    // Redis answers with a miss: the shadow must be deleted, not just bypassed.
    assert_eq!(cache.get_bytes("snapshot").await, None);
    assert_eq!(cache.local.get_bytes("snapshot").await, None);

    // The next outage must not resurrect the never-persisted value.
    open_fallback_circuit(&cache);
    assert_eq!(cache.get_bytes("snapshot").await, None);
}

#[tokio::test]
async fn successful_redis_hit_clears_divergent_local_shadow() {
    let (cache, redis) = cache_with_fake_redis(60);
    redis.insert("profile", b"redis-value");
    open_fallback_circuit(&cache);
    cache
        .set_bytes("profile", b"local-shadow".to_vec(), Some(60))
        .await;
    redis.set_fail_operations(false);
    cache.availability.mark_success(cache.availability.epoch());

    assert_eq!(
        cache.get_bytes("profile").await,
        Some(b"redis-value".to_vec())
    );
    assert_eq!(cache.local.get_bytes("profile").await, None);
}

#[tokio::test]
async fn successful_redis_set_clears_local_fallback_shadow() {
    let (cache, redis) = cache_with_fake_redis(60);
    open_fallback_circuit(&cache);
    cache
        .set_bytes("profile", b"local-shadow".to_vec(), Some(60))
        .await;
    cache.availability.mark_success(cache.availability.epoch());

    cache
        .set_bytes("profile", b"redis-value".to_vec(), Some(60))
        .await;

    assert_eq!(redis.set_call_count(), 1);
    assert!(redis.contains_key("profile"));
    assert_eq!(cache.local.get_bytes("profile").await, None);
    assert_eq!(
        cache.get_bytes("profile").await,
        Some(b"redis-value".to_vec())
    );
}

#[tokio::test]
async fn take_bytes_consumes_redis_entry_atomically() {
    let (cache, redis) = cache_with_fake_redis(60);
    redis.insert("challenge", b"value");

    assert_eq!(cache.take_bytes("challenge").await, Some(b"value".to_vec()));
    assert_eq!(cache.take_bytes("challenge").await, None);
    assert!(!redis.contains_key("challenge"));
    assert_eq!(redis.take_call_count(), 2);
    assert_eq!(
        redis.get_call_count(),
        0,
        "take should not read through a separate GET"
    );
}

#[tokio::test]
async fn take_bytes_consumes_local_fallback_when_circuit_is_open() {
    let (cache, redis) = cache_with_fake_redis(60);
    open_fallback_circuit(&cache);
    cache
        .set_bytes("challenge", b"local".to_vec(), Some(60))
        .await;

    assert_eq!(cache.take_bytes("challenge").await, Some(b"local".to_vec()));
    assert_eq!(cache.take_bytes("challenge").await, None);
    assert_eq!(
        redis.take_call_count(),
        0,
        "circuit-open take should skip Redis"
    );
}

#[tokio::test]
async fn take_bytes_falls_back_to_local_without_dropping_value_on_redis_failure() {
    let (cache, redis) = cache_with_fake_redis(60);
    open_fallback_circuit(&cache);
    cache
        .set_bytes("challenge", b"local".to_vec(), Some(60))
        .await;
    cache.availability.mark_success(cache.availability.epoch());
    redis.set_fail_operations(true);

    assert_eq!(cache.take_bytes("challenge").await, Some(b"local".to_vec()));
    assert_eq!(cache.take_bytes("challenge").await, None);
    assert_eq!(redis.take_call_count(), 1);
}

#[tokio::test]
async fn fallback_set_if_absent_stores_value_and_rejects_second_insert() {
    let (cache, redis) = cache_with_fake_redis(60);
    open_fallback_circuit(&cache);

    assert!(
        cache
            .set_bytes_if_absent("nonce", b"first".to_vec(), Some(60))
            .await
    );
    assert!(
        !cache
            .set_bytes_if_absent("nonce", b"second".to_vec(), Some(60))
            .await
    );

    assert_eq!(cache.get_bytes("nonce").await, Some(b"first".to_vec()));
    assert_eq!(redis.set_nx_call_count(), 0);
}

#[tokio::test]
async fn fallback_set_if_absent_is_atomic_for_concurrent_callers() {
    let (cache, redis) = cache_with_fake_redis(60);
    open_fallback_circuit(&cache);
    let cache = Arc::new(cache);
    let mut tasks = Vec::new();

    for index in 0..32 {
        let cache = cache.clone();
        tasks.push(tokio::spawn(async move {
            cache
                .set_bytes_if_absent(
                    "concurrent-nonce",
                    format!("value-{index}").into_bytes(),
                    Some(60),
                )
                .await
        }));
    }

    let inserted = futures::future::join_all(tasks)
        .await
        .into_iter()
        .map(|result| result.expect("fallback reservation task should not panic"))
        .filter(|inserted| *inserted)
        .count();

    assert_eq!(inserted, 1);
    assert!(cache.get_bytes("concurrent-nonce").await.is_some());
    assert_eq!(redis.set_nx_call_count(), 0);
}

#[tokio::test]
async fn fallback_entries_respect_zero_ttl_boundary() {
    let (cache, _redis) = cache_with_fake_redis(60);
    open_fallback_circuit(&cache);

    cache.set_bytes("expired", b"value".to_vec(), Some(0)).await;
    assert_eq!(cache.get_bytes("expired").await, None);

    assert!(
        cache
            .set_bytes_if_absent("zero-nonce", b"first".to_vec(), Some(0))
            .await
    );
    assert_eq!(cache.get_bytes("zero-nonce").await, None);
    assert!(
        cache
            .set_bytes_if_absent("zero-nonce", b"second".to_vec(), Some(0))
            .await
    );
}

#[tokio::test]
async fn fallback_entries_expire_after_configured_ttl() {
    let (cache, _redis) = cache_with_fake_redis(60);
    open_fallback_circuit(&cache);

    cache
        .set_bytes("short-lived", b"value".to_vec(), Some(1))
        .await;
    assert_eq!(
        cache.get_bytes("short-lived").await,
        Some(b"value".to_vec())
    );

    sleep(Duration::from_millis(1_100)).await;

    assert_eq!(cache.get_bytes("short-lived").await, None);
}

#[tokio::test]
async fn delete_clears_local_fallback_even_when_redis_is_unavailable() {
    let (cache, redis) = cache_with_fake_redis(60);
    open_fallback_circuit(&cache);
    cache
        .set_bytes("delete-me", b"value".to_vec(), Some(60))
        .await;

    cache.delete("delete-me").await;

    assert_eq!(cache.get_bytes("delete-me").await, None);
    assert_eq!(
        redis.delete_call_count(),
        0,
        "circuit-open delete should skip Redis"
    );
}

#[tokio::test]
async fn delete_many_removes_requested_redis_and_local_entries_in_one_batch() {
    let (cache, redis) = cache_with_fake_redis(60);
    redis.insert("remove:1", b"one");
    redis.insert("remove:2", b"two");
    redis.insert("keep", b"keep");
    open_fallback_circuit(&cache);
    cache
        .set_bytes("remove:local", b"local".to_vec(), Some(60))
        .await;
    cache.availability.mark_success(cache.availability.epoch());

    cache
        .delete_many(&[
            "remove:1".to_string(),
            "remove:2".to_string(),
            "remove:local".to_string(),
            "missing".to_string(),
        ])
        .await;
    cache.delete_many(&[]).await;

    assert!(!redis.contains_key("remove:1"));
    assert!(!redis.contains_key("remove:2"));
    assert!(redis.contains_key("keep"));
    assert_eq!(cache.local.get_bytes("remove:local").await, None);
    assert_eq!(redis.delete_keys_call_count(), 1);
}

#[tokio::test]
async fn delete_many_clears_local_only_when_circuit_is_open() {
    let (cache, redis) = cache_with_fake_redis(60);
    open_fallback_circuit(&cache);
    cache
        .set_bytes("remove:local", b"local".to_vec(), Some(60))
        .await;

    cache.delete_many(&["remove:local".to_string()]).await;

    assert_eq!(cache.get_bytes("remove:local").await, None);
    assert_eq!(
        redis.delete_keys_call_count(),
        0,
        "circuit-open batch delete should skip Redis"
    );
}

#[test]
fn escape_scan_glob_literal_escapes_redis_glob_metacharacters() {
    assert_eq!(escape_scan_glob_literal("plain:prefix:"), "plain:prefix:");
    assert_eq!(escape_scan_glob_literal("a*b"), "a\\*b");
    assert_eq!(escape_scan_glob_literal("a?b"), "a\\?b");
    assert_eq!(escape_scan_glob_literal("[ab]"), "\\[ab\\]");
    assert_eq!(escape_scan_glob_literal("a\\b"), "a\\\\b");
    // The backslash must be doubled first, or an input backslash would end up
    // escaping one of the escape sequences we add afterwards.
    assert_eq!(escape_scan_glob_literal("\\*"), "\\\\\\*");
}

#[tokio::test]
async fn invalidate_prefix_clears_local_fallback_even_when_redis_is_unavailable() {
    let (cache, redis) = cache_with_fake_redis(60);
    open_fallback_circuit(&cache);
    cache.set_bytes("folder:1", b"one".to_vec(), Some(60)).await;
    cache.set_bytes("folder:2", b"two".to_vec(), Some(60)).await;
    cache.set_bytes("other:1", b"keep".to_vec(), Some(60)).await;

    cache.invalidate_prefix("folder:").await;

    assert_eq!(cache.get_bytes("folder:1").await, None);
    assert_eq!(cache.get_bytes("folder:2").await, None);
    assert_eq!(cache.get_bytes("other:1").await, Some(b"keep".to_vec()));
    assert_eq!(
        redis.scan_call_count(),
        0,
        "circuit-open prefix invalidation should skip Redis"
    );
}

#[tokio::test]
async fn invalidate_prefix_deletes_matching_redis_keys_and_local_shadow() {
    let (cache, redis) = cache_with_fake_redis(60);
    redis.insert("folder:1", b"one");
    redis.insert("folder:2", b"two");
    redis.insert("other:1", b"keep");
    open_fallback_circuit(&cache);
    cache
        .set_bytes("folder:local", b"local".to_vec(), Some(60))
        .await;
    cache.availability.mark_success(cache.availability.epoch());

    cache.invalidate_prefix("folder:").await;

    assert!(!redis.contains_key("folder:1"));
    assert!(!redis.contains_key("folder:2"));
    assert!(redis.contains_key("other:1"));
    assert_eq!(cache.local.get_bytes("folder:local").await, None);
    assert_eq!(redis.scan_call_count(), 1);
    assert_eq!(redis.delete_keys_call_count(), 1);
}

#[tokio::test]
async fn invalidate_prefix_scans_and_deletes_multiple_redis_pages() {
    let (cache, redis) = cache_with_fake_redis(60);
    for index in 0..5 {
        redis.insert(&format!("folder:{index}"), b"value");
    }
    redis.insert("other:1", b"keep");

    cache.invalidate_prefix("folder:").await;

    for index in 0..5 {
        assert!(!redis.contains_key(&format!("folder:{index}")));
    }
    assert!(redis.contains_key("other:1"));
    assert_eq!(redis.scan_call_count(), 3);
    assert_eq!(redis.delete_keys_call_count(), 3);
}

#[tokio::test]
async fn health_check_reports_fallback_without_pinging_redis_while_circuit_is_open() {
    let (cache, redis) = cache_with_fake_redis(60);
    open_fallback_circuit(&cache);

    let error = cache
        .health_check()
        .await
        .expect_err("open fallback circuit should report degraded Redis health");

    assert!(
        error
            .to_string()
            .contains("redis cache is in fallback mode")
    );
    assert_eq!(redis.ping_call_count(), 0);
}

#[tokio::test]
async fn increment_counts_in_redis_and_clears_a_local_shadow() {
    let (cache, redis) = cache_with_fake_redis(60);
    // A shadow left in the local fallback by an earlier outage.
    cache.local.increment("counter", 7, Some(60)).await;

    assert_eq!(cache.increment("counter", 1, Some(60)).await, Some(1));
    assert_eq!(cache.increment("counter", 2, Some(60)).await, Some(3));
    assert_eq!(redis.increment_call_count(), 2);
    assert_eq!(cache.local.get_bytes("counter").await, None);
    assert!(cache.redis_unavailable_for().is_none());
}

#[tokio::test]
async fn increment_counts_locally_while_the_circuit_is_open() {
    let (cache, redis) = cache_with_fake_redis(60);
    open_fallback_circuit(&cache);

    for expected in 1..=3 {
        assert_eq!(
            cache.increment("counter", 1, Some(60)).await,
            Some(expected)
        );
    }
    assert_eq!(
        redis.increment_call_count(),
        0,
        "Redis is skipped while open"
    );
    assert_eq!(cache.get_bytes("counter").await, Some(b"3".to_vec()));
}

#[tokio::test]
async fn increment_falls_back_locally_and_opens_the_circuit_when_redis_is_unreachable() {
    let (cache, redis) = cache_with_fake_redis(60);
    redis.set_fail_operations(true);

    assert_eq!(cache.increment("counter", 1, Some(60)).await, Some(1));
    assert!(cache.redis_unavailable_for().is_some());
    assert_eq!(cache.increment("counter", 1, Some(60)).await, Some(2));
    assert_eq!(
        redis.increment_call_count(),
        1,
        "the open circuit skips Redis"
    );
    assert!(!redis.contains_key("counter"));
}

#[tokio::test]
async fn increment_command_error_falls_back_for_that_call_without_opening_the_circuit() {
    let (cache, redis) = cache_with_fake_redis(60);
    redis.set_fail_command_errors(true);

    assert_eq!(cache.increment("counter", 1, Some(60)).await, Some(1));
    assert!(cache.redis_unavailable_for().is_none());
    assert_eq!(redis.increment_call_count(), 1);

    redis.set_fail_command_errors(false);
    // Redis answers again and is authoritative; the local shadow is dropped.
    assert_eq!(cache.increment("counter", 1, Some(60)).await, Some(1));
    assert_eq!(cache.local.get_bytes("counter").await, None);
}

#[tokio::test]
async fn increment_rejected_by_redis_does_not_fall_back() {
    let (cache, redis) = cache_with_fake_redis(60);
    redis.insert("counter", b"not a number");

    assert_eq!(cache.increment("counter", 1, Some(60)).await, None);
    assert!(cache.redis_unavailable_for().is_none());
    assert_eq!(
        cache.local.get_bytes("counter").await,
        None,
        "a rejected value is not a reason to count elsewhere"
    );
}

#[tokio::test]
async fn increment_rejects_oversized_deltas_without_contacting_redis() {
    let (cache, redis) = cache_with_fake_redis(60);
    for delta in [crate::MAX_COUNTER_VALUE + 1, u64::MAX] {
        assert_eq!(cache.increment("counter", delta, Some(60)).await, None);
    }
    assert_eq!(redis.increment_call_count(), 0);
    open_fallback_circuit(&cache);
    assert_eq!(cache.increment("counter", u64::MAX, Some(60)).await, None);
    assert_eq!(cache.local.get_bytes("counter").await, None);
}

#[tokio::test]
async fn increment_with_zero_ttl_uses_the_same_contract_in_the_fallback() {
    let (cache, _redis) = cache_with_fake_redis(60);
    open_fallback_circuit(&cache);
    assert_eq!(cache.increment("counter", 4, Some(0)).await, Some(4));
    assert_eq!(cache.get_bytes("counter").await, None);
    let (zero_default, _redis) = cache_with_fake_redis(0);
    open_fallback_circuit(&zero_default);
    assert_eq!(zero_default.increment("counter", 4, None).await, Some(4));
    assert_eq!(zero_default.get_bytes("counter").await, None);
}

#[tokio::test]
async fn zero_ttl_set_deletes_key_instead_of_issuing_set_ex() {
    let (cache, redis) = cache_with_fake_redis(60);
    redis.insert("ephemeral", b"old");

    cache.set_bytes("ephemeral", b"new".to_vec(), Some(0)).await;

    assert_eq!(
        redis.set_call_count(),
        0,
        "zero-TTL set must not issue SETEX"
    );
    assert_eq!(redis.delete_call_count(), 1);
    assert!(!redis.contains_key("ephemeral"));
    assert!(
        cache.availability.unavailable_for(Instant::now()).is_none(),
        "zero-TTL set must not open the fallback circuit"
    );
    assert_eq!(cache.get_bytes("ephemeral").await, None);
    assert_eq!(
        redis.get_call_count(),
        1,
        "circuit stays closed, so the read reaches Redis"
    );
}

#[tokio::test]
async fn zero_ttl_set_if_absent_reports_absence_without_storing() {
    let (cache, redis) = cache_with_fake_redis(60);

    assert!(
        cache
            .set_bytes_if_absent("nonce", b"v".to_vec(), Some(0))
            .await
    );
    assert_eq!(
        redis.set_nx_call_count(),
        0,
        "zero-TTL insert must not issue SET NX EX"
    );
    assert!(!redis.contains_key("nonce"));
    assert_eq!(cache.get_bytes("nonce").await, None);
    assert!(
        cache
            .set_bytes_if_absent("nonce", b"v2".to_vec(), Some(0))
            .await,
        "nothing is retained, so a second zero-TTL insert also succeeds"
    );

    redis.insert("live", b"real");
    assert!(
        !cache
            .set_bytes_if_absent("live", b"v".to_vec(), Some(0))
            .await,
        "an existing live value rejects the insert"
    );
    assert_eq!(cache.get_bytes("live").await, Some(b"real".to_vec()));
}

#[tokio::test]
async fn zero_ttl_set_if_absent_with_open_circuit_uses_local_semantics() {
    let (cache, redis) = cache_with_fake_redis(60);
    open_fallback_circuit(&cache);

    assert!(
        cache
            .set_bytes_if_absent("nonce", b"v".to_vec(), Some(0))
            .await
    );
    assert_eq!(
        redis.get_call_count(),
        0,
        "circuit-open existence check should skip Redis"
    );
    assert_eq!(cache.get_bytes("nonce").await, None);
    assert!(
        cache
            .set_bytes_if_absent("nonce", b"v2".to_vec(), Some(0))
            .await,
        "local zero-TTL entries expire immediately and stay insertable"
    );
}

#[tokio::test]
async fn zero_ttl_set_with_open_circuit_only_clears_local_shadow() {
    let (cache, redis) = cache_with_fake_redis(60);
    open_fallback_circuit(&cache);
    cache.set_bytes("shadow", b"local".to_vec(), Some(60)).await;

    cache.set_bytes("shadow", b"gone".to_vec(), Some(0)).await;

    assert_eq!(
        redis.delete_call_count(),
        0,
        "circuit-open zero-TTL set should skip the Redis delete"
    );
    assert_eq!(cache.local.get_bytes("shadow").await, None);
    assert_eq!(cache.get_bytes("shadow").await, None);
}

#[tokio::test]
async fn zero_default_ttl_treats_missing_ttl_as_immediate_expiry() {
    let (cache, redis) = cache_with_fake_redis(0);

    cache.set_bytes("key", b"value".to_vec(), None).await;

    assert_eq!(redis.set_call_count(), 0);
    assert_eq!(redis.delete_call_count(), 1);
    assert_eq!(cache.get_bytes("key").await, None);
}

#[tokio::test]
async fn command_error_falls_back_for_single_operation_without_opening_circuit() {
    let (cache, redis) = cache_with_fake_redis(60);
    redis.set_fail_command_errors(true);

    cache
        .set_bytes("session", b"fallback".to_vec(), Some(60))
        .await;

    assert_eq!(redis.set_call_count(), 1);
    assert_eq!(
        cache.local.get_bytes("session").await,
        Some(b"fallback".to_vec()),
        "the failed operation still falls back locally"
    );
    assert!(
        cache.availability.unavailable_for(Instant::now()).is_none(),
        "command errors must not open the fallback circuit"
    );

    redis.set_fail_command_errors(false);
    redis.insert("session", b"redis-value");
    assert_eq!(
        cache.get_bytes("session").await,
        Some(b"redis-value".to_vec()),
        "later operations keep reaching Redis"
    );
}

#[tokio::test]
async fn transient_server_error_opens_fallback_circuit() {
    let (cache, redis) = cache_with_fake_redis(60);
    redis.set_fail_operations(true);

    cache
        .set_bytes("session", b"value".to_vec(), Some(60))
        .await;

    assert!(
        cache.availability.unavailable_for(Instant::now()).is_some(),
        "I/O errors still open the fallback circuit"
    );
}
