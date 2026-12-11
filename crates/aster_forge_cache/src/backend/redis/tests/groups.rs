//! Cache groups on the Redis backend, with the fake client: what reaches Redis, the outage
//! fallback, and deletes Redis did not confirm.

use super::*;
use crate::CacheGroup;
use crate::FillOutcome;
use crate::backend::redis::RedisOperation;
use crate::backend::redis::pending::PENDING_DELETES_CAP;

async fn fill<R: RedisClient>(
    cache: &RedisCacheInner<R>,
    group: &CacheGroup,
    leaf: &str,
    value: &[u8],
) {
    let lookup = cache.lookup_in_group(group, leaf).await;
    assert_eq!(
        cache
            .fill_in_group(lookup.fill, value.to_vec(), Some(60))
            .await,
        FillOutcome::Stored
    );
}

async fn read<R: RedisClient>(
    cache: &RedisCacheInner<R>,
    group: &CacheGroup,
    leaf: &str,
) -> Option<Vec<u8>> {
    cache.lookup_in_group(group, leaf).await.value
}

/// A lookup and a fill are one script call each; an invalidation is one `DEL`, of one key,
/// whether the group holds one entry or five hundred.
#[tokio::test]
async fn invalidation_is_one_delete_whatever_the_group_holds() {
    let (cache, redis) = cache_with_fake_redis(60);
    for entries in [1_usize, 500] {
        let group = CacheGroup::new("count").child(entries);
        let lookups = redis.group_lookup_call_count();
        let fills = redis.group_fill_call_count();
        for index in 0..entries {
            fill(&cache, &group, &index.to_string(), b"value").await;
        }
        assert_eq!(redis.group_lookup_call_count() - lookups, entries);
        assert_eq!(redis.group_fill_call_count() - fills, entries);

        let deletes = redis.delete_keys_call_count();
        let keys = redis.group_key_count();
        cache.invalidate_group(&group).await;
        assert_eq!(redis.delete_keys_call_count() - deletes, 1);
        assert_eq!(keys - redis.group_key_count(), 1, "{entries} entries");
        assert_eq!(read(&cache, &group, "0").await, None);
    }
}

/// While the circuit is open, groups live in the local fallback; when Redis recovers they are
/// voided, so the next outage cannot serve a value filled during the last one.
#[tokio::test]
async fn fallback_groups_do_not_outlive_the_outage() {
    let (cache, redis) = cache_with_fake_redis(60);
    let group = CacheGroup::new("outage");
    open_fallback_circuit(&cache);
    fill(&cache, &group, "x", b"local").await;
    assert_eq!(read(&cache, &group, "x").await, Some(b"local".to_vec()));
    let pending = cache.lookup_in_group(&group, "y").await;
    assert_eq!(redis.group_lookup_call_count(), 0);

    expire_cooldown(&cache);
    cache.health_check().await.expect("redis is back");
    assert_eq!(
        cache
            .fill_in_group(pending.fill, b"late".to_vec(), Some(60))
            .await,
        FillOutcome::NotStored,
        "a fallback fill from before the recovery is void"
    );
    assert_eq!(read(&cache, &group, "x").await, None, "Redis never had it");
    open_fallback_circuit(&cache);
    assert_eq!(
        read(&cache, &group, "x").await,
        None,
        "the next outage starts empty"
    );
}

/// An invalidation Redis did not get is kept: this instance reads groups from its fallback until
/// the delete lands, and the delete lands before its next read from Redis.
#[tokio::test]
async fn an_unconfirmed_invalidation_lands_before_the_next_redis_read() {
    let (cache, redis) = cache_with_fake_redis(60);
    let group = CacheGroup::new("kept");
    fill(&cache, &group, "x", b"old").await;

    redis.set_fail_operations(Faults::Injected);
    cache.invalidate_group(&group).await;
    assert!(!cache.pending.is_empty());
    redis.set_fail_operations(Faults::Cleared);
    // The circuit is open: the fallback answers, and it never had the value.
    assert_eq!(read(&cache, &group, "x").await, None);

    expire_cooldown(&cache);
    let deletes = redis.delete_keys_call_count();
    assert_eq!(read(&cache, &group, "x").await, None);
    assert_eq!(redis.delete_keys_call_count() - deletes, 1);
    assert!(cache.pending.is_empty());
    fill(&cache, &group, "x", b"new").await;
    assert_eq!(read(&cache, &group, "x").await, Some(b"new".to_vec()));
}

/// A delete Redis refuses (a command error, the circuit stays closed) is kept too, and until it
/// lands lookups are uncached misses rather than reads of the value it should have removed.
#[tokio::test]
async fn a_refused_delete_keeps_groups_off_redis_until_it_lands() {
    let (cache, redis) = cache_with_fake_redis(60);
    let group = CacheGroup::new("refused");
    fill(&cache, &group, "x", b"old").await;
    fill(&cache, &group, "y", b"old").await;

    redis.refuse_deletes.store(true, Ordering::SeqCst);
    cache.delete_in_group(&group, &["x"]).await;
    let lookup = cache.lookup_in_group(&group, "x").await;
    assert_eq!(lookup.value, None, "not the value the delete should remove");
    assert_eq!(
        cache
            .fill_in_group(lookup.fill, b"x".to_vec(), Some(60))
            .await,
        FillOutcome::NotStored
    );
    assert_eq!(read(&cache, &group, "y").await, None);
    assert!(redis_unavailable_for(&cache).is_none(), "no outage");

    redis.refuse_deletes.store(false, Ordering::SeqCst);
    assert_eq!(read(&cache, &group, "y").await, Some(b"old".to_vec()));
    assert_eq!(read(&cache, &group, "x").await, None);
}

/// A command error on the lookup itself is an uncached miss, not a read of the fallback.
#[tokio::test]
async fn a_command_error_is_an_uncached_miss() {
    let (cache, redis) = cache_with_fake_redis(60);
    let group = CacheGroup::new("command");
    redis.set_fail_command_errors(Faults::Injected);
    let lookup = cache.lookup_in_group(&group, "x").await;
    assert_eq!(lookup.value, None);
    assert_eq!(
        cache
            .fill_in_group(lookup.fill, b"x".to_vec(), Some(60))
            .await,
        FillOutcome::NotStored
    );
    redis.set_fail_command_errors(Faults::Cleared);
    assert_eq!(read(&cache, &group, "x").await, None);
    assert!(redis_unavailable_for(&cache).is_none());
}

/// Past the bound, kept deletes collapse into their roots: counted and logged once, and when
/// they land every group under those roots is invalidated, so nothing asked for is lost.
#[tokio::test]
async fn kept_deletes_past_the_bound_invalidate_their_roots() {
    let (cache, redis, recorder) = cache_with_recorder();
    let teams = CacheGroup::new("teams");
    let other = CacheGroup::new("other");
    fill(&cache, &teams.child(1), "member", b"old").await;
    fill(&cache, &other, "x", b"kept").await;

    redis.refuse_deletes.store(true, Ordering::SeqCst);
    let leaves: Vec<String> = (0..=PENDING_DELETES_CAP).map(|i| i.to_string()).collect();
    let leaves: Vec<&str> = leaves.iter().map(String::as_str).collect();
    cache.delete_in_group(&teams.child(2), &leaves).await;
    assert!(
        other_events(&recorder).contains(&crate::CacheEvent::GroupDeletesCollapsed),
        "the collapse is counted"
    );

    redis.refuse_deletes.store(false, Ordering::SeqCst);
    assert_eq!(read(&cache, &teams.child(1), "member").await, None);
    assert!(cache.pending.is_empty());
    assert_eq!(read(&cache, &other, "x").await, Some(b"kept".to_vec()));
}

/// Fills of one backend kind store nothing in another, and a detached fill stores nothing.
#[tokio::test]
async fn foreign_and_detached_fills_store_nothing() {
    let (cache, redis) = cache_with_fake_redis(60);
    let group = CacheGroup::new("foreign");
    let memory = MemoryCache::new(60, crate::CacheMetrics::disabled());
    let local = memory.lookup_in_group(&group, "x").await;
    assert_eq!(
        cache
            .fill_in_group(local.fill, b"x".to_vec(), Some(60))
            .await,
        FillOutcome::NotStored
    );
    let detached = crate::GroupLookup::uncached();
    assert_eq!(
        cache
            .fill_in_group(detached.fill, b"x".to_vec(), Some(60))
            .await,
        FillOutcome::NotStored
    );
    let remote = cache.lookup_in_group(&group, "x").await;
    assert_eq!(
        memory
            .fill_in_group(remote.fill, b"x".to_vec(), Some(60))
            .await,
        FillOutcome::NotStored
    );
    assert_eq!(redis.group_fill_call_count(), 0);
}

/// A fallback lookup that straddles a recovery: Redis fails the lookup, and before the backend
/// falls back, another operation's success closes the circuit and voids the fallback groups. The
/// lookup was tagged with the epoch read before Redis was tried, so its fill stores nothing and
/// no value outlives the outage.
#[tokio::test]
async fn a_fallback_lookup_that_straddles_a_recovery_stores_nothing() {
    let redis = Arc::new(FakeRedisClient::default());
    let cache = Arc::new(RedisCacheInner::new(
        redis.clone(),
        60,
        crate::CacheMetrics::disabled(),
    ));
    let group = CacheGroup::new("straddle");
    // An outage whose cooldown has passed: the next operation probes Redis.
    expire_cooldown(&*cache);
    redis.set_fail_operations(Faults::Injected);
    let weak = Arc::downgrade(&cache);
    *redis.group_lookup_hook.lock().unwrap() = Some(Box::new(move || {
        // Another operation's success closes the circuit while this lookup is in flight.
        if let Some(cache) = weak.upgrade() {
            let epoch = cache
                .availability
                .admit(Instant::now())
                .expect("the probing circuit admits this operation too");
            cache.mark_redis_success(RedisOperation::Get, epoch);
        }
    }));

    let lookup = cache.lookup_in_group(&group, "x").await;
    assert_eq!(lookup.value, None);
    assert_eq!(
        cache
            .fill_in_group(lookup.fill, b"from-the-outage".to_vec(), Some(60))
            .await,
        FillOutcome::NotStored,
        "the recovery voided the lookup"
    );
    *redis.group_lookup_hook.lock().unwrap() = None;
    // The failed probe reopened the circuit: this read is the fallback's, and it is empty.
    assert!(redis_unavailable_for(&cache).is_some());
    assert_eq!(read(&*cache, &group, "x").await, None);
}
