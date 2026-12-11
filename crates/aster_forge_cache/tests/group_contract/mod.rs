//! Backend-independent cache-group contract, run against the memory backend and a real Redis.
//! Every scenario works under its own child of the `contract` root, named by the caller's
//! prefix, so scenarios sharing a persistent Redis never see each other's entries.

#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use aster_forge_cache::{CacheBackend, CacheExt, CacheGroup};

const LONG_TTL: Option<u64> = Some(3_600);

fn scenario(prefix: &str, name: &str) -> CacheGroup {
    CacheGroup::new("contract").child(prefix).child(name)
}

async fn fill(cache: &Arc<dyn CacheBackend>, group: &CacheGroup, leaf: &str, value: &[u8]) {
    let lookup = cache.lookup_in_group(group, leaf).await;
    assert_eq!(
        cache
            .fill_in_group(lookup.fill, value.to_vec(), LONG_TTL)
            .await,
        aster_forge_cache::FillOutcome::Stored,
        "a fill right after its lookup lands"
    );
}

async fn read(cache: &Arc<dyn CacheBackend>, group: &CacheGroup, leaf: &str) -> Option<Vec<u8>> {
    cache.lookup_in_group(group, leaf).await.value
}

/// A miss, a fill, then hits; another leaf and another group are independent; the JSON
/// extension round-trips and treats a value that does not deserialize as a miss.
pub async fn fills_and_reads(cache: Arc<dyn CacheBackend>, prefix: &str) {
    let group = scenario(prefix, "round-trip");
    assert_eq!(read(&cache, &group, "a").await, None);
    fill(&cache, &group, "a", b"one").await;
    assert_eq!(read(&cache, &group, "a").await, Some(b"one".to_vec()));
    assert_eq!(read(&cache, &group, "a").await, Some(b"one".to_vec()));
    assert_eq!(read(&cache, &group, "b").await, None);
    assert_eq!(read(&cache, &scenario(prefix, "other"), "a").await, None);

    let lookup = cache.lookup::<Vec<String>>(&group, "json").await;
    assert_eq!(lookup.value, None);
    assert_eq!(
        cache.fill(lookup.fill, &vec!["x", "y"], LONG_TTL).await,
        aster_forge_cache::FillOutcome::Stored
    );
    assert_eq!(
        cache.lookup::<Vec<String>>(&group, "json").await.value,
        Some(vec!["x".to_string(), "y".to_string()])
    );
    let lookup = cache.lookup::<u32>(&group, "json").await;
    assert_eq!(lookup.value, None, "a value of another shape is a miss");
    assert_eq!(
        cache.fill(lookup.fill, &7_u32, LONG_TTL).await,
        aster_forge_cache::FillOutcome::Stored,
        "its fill replaces it"
    );
    assert_eq!(cache.lookup::<u32>(&group, "json").await.value, Some(7));
}

/// Group names and byte keys are separate namespaces, and segments are length-prefixed: `a:b/c`
/// and `a/b:c` are different groups.
pub async fn namespaces_do_not_collide(cache: Arc<dyn CacheBackend>, prefix: &str) {
    let base = scenario(prefix, "names");
    let left = base.child("a:b").child("c");
    let right = base.child("a").child("b:c");
    fill(&cache, &left, "x", b"left").await;
    assert_eq!(read(&cache, &right, "x").await, None);
    fill(&cache, &right, "x", b"right").await;
    assert_eq!(read(&cache, &left, "x").await, Some(b"left".to_vec()));
    cache.invalidate_group(&right).await;
    assert_eq!(read(&cache, &left, "x").await, Some(b"left".to_vec()));

    let byte_key = format!("{prefix}:names:x");
    cache
        .set_bytes(&byte_key, b"bytes".to_vec(), LONG_TTL)
        .await;
    cache.invalidate_group(&left).await;
    assert_eq!(cache.get_bytes(&byte_key).await, Some(b"bytes".to_vec()));
    cache.delete(&byte_key).await;
}

/// Invalidating a group hides all its entries and the entries of every group under it, and
/// nothing outside it; the group fills again afterwards.
pub async fn invalidation_is_nested_and_scoped(cache: Arc<dyn CacheBackend>, prefix: &str) {
    let root = scenario(prefix, "nested");
    let alice = root.child("personal:7");
    let bob = root.child("personal:8");
    let sibling = scenario(prefix, "nested-sibling");
    for group in [&root, &alice, &bob, &sibling] {
        fill(&cache, group, "path", b"old").await;
    }

    cache.invalidate_group(&alice).await;
    assert_eq!(read(&cache, &alice, "path").await, None);
    assert_eq!(read(&cache, &bob, "path").await, Some(b"old".to_vec()));
    assert_eq!(read(&cache, &root, "path").await, Some(b"old".to_vec()));

    fill(&cache, &alice, "path", b"new").await;
    assert_eq!(read(&cache, &alice, "path").await, Some(b"new".to_vec()));

    cache.invalidate_group(&root).await;
    for group in [&root, &alice, &bob] {
        assert_eq!(read(&cache, group, "path").await, None);
    }
    assert_eq!(read(&cache, &sibling, "path").await, Some(b"old".to_vec()));
    // Invalidating an empty or unknown group is harmless.
    cache.invalidate_group(&root.child("never-used")).await;
    cache.invalidate_group(&root).await;
}

/// The read-then-backfill race: a value loaded after a lookup is never stored once an
/// invalidation of any of its groups, or a delete of the entry, came between.
pub async fn backfill_after_invalidation_is_refused(cache: Arc<dyn CacheBackend>, prefix: &str) {
    let root = scenario(prefix, "backfill");
    let group = root.child("team:3");

    // Miss, the source changes and invalidates, then the stale load comes back.
    let stale = cache.lookup_in_group(&group, "a").await;
    cache.invalidate_group(&group).await;
    assert_eq!(
        cache
            .fill_in_group(stale.fill, b"stale".to_vec(), LONG_TTL)
            .await,
        aster_forge_cache::FillOutcome::NotStored
    );
    assert_eq!(read(&cache, &group, "a").await, None);

    // The same when a lookup of another entry recreated the group's generation before the
    // stale fill: the fill compares against the new generation, never just the entry version.
    let stale = cache.lookup_in_group(&group, "a").await;
    cache.invalidate_group(&group).await;
    assert_eq!(read(&cache, &group, "other").await, None);
    assert_eq!(
        cache
            .fill_in_group(stale.fill, b"stale".to_vec(), LONG_TTL)
            .await,
        aster_forge_cache::FillOutcome::NotStored
    );
    assert_eq!(read(&cache, &group, "a").await, None);

    // The same through an invalidation of the parent.
    let stale = cache.lookup_in_group(&group, "a").await;
    cache.invalidate_group(&root).await;
    assert_eq!(
        cache
            .fill_in_group(stale.fill, b"stale".to_vec(), LONG_TTL)
            .await,
        aster_forge_cache::FillOutcome::NotStored
    );
    assert_eq!(read(&cache, &group, "a").await, None);

    // And through a delete of the entry.
    let stale = cache.lookup_in_group(&group, "a").await;
    cache.delete_in_group(&group, &["a"]).await;
    assert_eq!(
        cache
            .fill_in_group(stale.fill, b"stale".to_vec(), LONG_TTL)
            .await,
        aster_forge_cache::FillOutcome::NotStored
    );
    assert_eq!(read(&cache, &group, "a").await, None);

    // A hit's fill refreshes the value while nothing changed, and is refused after a change.
    fill(&cache, &group, "a", b"v1").await;
    let hit = cache.lookup_in_group(&group, "a").await;
    assert_eq!(hit.value, Some(b"v1".to_vec()));
    assert_eq!(
        cache
            .fill_in_group(hit.fill, b"v2".to_vec(), LONG_TTL)
            .await,
        aster_forge_cache::FillOutcome::Stored
    );
    assert_eq!(read(&cache, &group, "a").await, Some(b"v2".to_vec()));
    let hit = cache.lookup_in_group(&group, "a").await;
    cache.invalidate_group(&group).await;
    assert_eq!(
        cache
            .fill_in_group(hit.fill, b"v3".to_vec(), LONG_TTL)
            .await,
        aster_forge_cache::FillOutcome::NotStored
    );
    assert_eq!(read(&cache, &group, "a").await, None);
}

/// Concurrent misses share one marker: the first fill lands, every later one is refused, and
/// a fill is good for one write.
pub async fn concurrent_misses_share_one_fill(cache: Arc<dyn CacheBackend>, prefix: &str) {
    const RACERS: usize = 8;
    let group = scenario(prefix, "shared");
    let first = cache.lookup_in_group(&group, "a").await;
    let second = cache.lookup_in_group(&group, "a").await;
    assert_eq!((first.value.as_ref(), second.value.as_ref()), (None, None));
    assert_eq!(
        cache
            .fill_in_group(second.fill, b"second".to_vec(), LONG_TTL)
            .await,
        aster_forge_cache::FillOutcome::Stored
    );
    assert_eq!(
        cache
            .fill_in_group(first.fill, b"first".to_vec(), LONG_TTL)
            .await,
        aster_forge_cache::FillOutcome::NotStored
    );
    assert_eq!(read(&cache, &group, "a").await, Some(b"second".to_vec()));

    // The same race run concurrently: of eight fills sharing one marker, exactly one lands, and
    // the stored value is the winner's.
    let group = scenario(prefix, "shared-concurrent");
    let mut fills = Vec::with_capacity(RACERS);
    for _ in 0..RACERS {
        let lookup = cache.lookup_in_group(&group, "a").await;
        assert_eq!(lookup.value, None);
        fills.push(lookup.fill);
    }
    let barrier = Arc::new(tokio::sync::Barrier::new(RACERS));
    let racers: Vec<_> = fills
        .into_iter()
        .enumerate()
        .map(|(index, fill)| {
            let cache = Arc::clone(&cache);
            let barrier = Arc::clone(&barrier);
            tokio::spawn(async move {
                barrier.wait().await;
                let value = format!("racer-{index}").into_bytes();
                (cache.fill_in_group(fill, value.clone(), LONG_TTL).await
                    == aster_forge_cache::FillOutcome::Stored)
                    .then_some(value)
            })
        })
        .collect();
    let mut winners = Vec::new();
    for racer in racers {
        if let Some(value) = racer.await.expect("racer task") {
            winners.push(value);
        }
    }
    assert_eq!(winners.len(), 1, "exactly one concurrent fill lands");
    assert_eq!(read(&cache, &group, "a").await, winners.pop());
}

/// Deleting entries removes exactly those; a zero-TTL fill stores nothing and removes the
/// entry, like `set_bytes`.
pub async fn deletes_and_zero_ttl(cache: Arc<dyn CacheBackend>, prefix: &str) {
    let group = scenario(prefix, "delete");
    for leaf in ["a", "b", "c"] {
        fill(&cache, &group, leaf, leaf.as_bytes()).await;
    }
    cache.delete_in_group(&group, &["a", "c", "missing"]).await;
    cache.delete_in_group(&group, &[]).await;
    assert_eq!(read(&cache, &group, "a").await, None);
    assert_eq!(read(&cache, &group, "b").await, Some(b"b".to_vec()));
    assert_eq!(read(&cache, &group, "c").await, None);

    let hit = cache.lookup_in_group(&group, "b").await;
    assert_eq!(
        cache
            .fill_in_group(hit.fill, b"gone".to_vec(), Some(0))
            .await,
        aster_forge_cache::FillOutcome::NotStored
    );
    assert_eq!(read(&cache, &group, "b").await, None);
}

/// Many entries go with one invalidation, and the group fills again at once.
pub async fn many_entries_go_with_one_invalidation(cache: Arc<dyn CacheBackend>, prefix: &str) {
    const ENTRIES: usize = 2_000;
    let group = scenario(prefix, "many");
    for index in 0..ENTRIES {
        fill(&cache, &group, &index.to_string(), b"old").await;
    }
    cache.invalidate_group(&group).await;
    for index in (0..ENTRIES).step_by(97) {
        assert_eq!(read(&cache, &group, &index.to_string()).await, None);
    }
    fill(&cache, &group, "0", b"new").await;
    assert_eq!(read(&cache, &group, "0").await, Some(b"new".to_vec()));
}

/// Linearizability under load: readers run lookup, load from a versioned source, fill; a writer
/// bumps the source and invalidates. A lookup that starts after invalidation `k` returned never
/// sees a value older than `k`, and once the writer is done every read is the final version.
pub async fn reads_after_an_invalidation_are_never_older(
    cache: Arc<dyn CacheBackend>,
    prefix: &str,
) {
    const READERS: usize = 8;
    const WRITES: u64 = 200;
    let group = scenario(prefix, "linearizable");
    let source = Arc::new(AtomicU64::new(0));
    let invalidated = Arc::new(AtomicU64::new(0));
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    // Readers that finished one read: the writes start once all have, so a loaded machine that
    // schedules the readers late still races them against the invalidations.
    let reading = Arc::new(std::sync::atomic::AtomicUsize::new(0));

    let readers: Vec<_> = (0..READERS)
        .map(|reader| {
            let cache = Arc::clone(&cache);
            let group = group.clone();
            let source = Arc::clone(&source);
            let invalidated = Arc::clone(&invalidated);
            let done = Arc::clone(&done);
            let reading = Arc::clone(&reading);
            tokio::spawn(async move {
                let leaf = (reader % 2).to_string();
                let mut reads = 0_u64;
                while !done.load(Ordering::SeqCst) {
                    let floor = invalidated.load(Ordering::SeqCst);
                    let lookup = cache.lookup::<u64>(&group, &leaf).await;
                    if let Some(version) = lookup.value {
                        assert!(
                            version >= floor,
                            "read version {version} after invalidation {floor} returned"
                        );
                    } else {
                        let loaded = source.load(Ordering::SeqCst);
                        // A fill an invalidation voided stores nothing; the next read loads again.
                        let _stored = cache.fill(lookup.fill, &loaded, LONG_TTL).await;
                    }
                    reads += 1;
                    if reads == 1 {
                        reading.fetch_add(1, Ordering::SeqCst);
                    }
                    tokio::task::yield_now().await;
                }
                reads
            })
        })
        .collect();

    while reading.load(Ordering::SeqCst) < READERS {
        tokio::task::yield_now().await;
    }
    for version in 1..=WRITES {
        source.store(version, Ordering::SeqCst);
        cache.invalidate_group(&group).await;
        invalidated.store(version, Ordering::SeqCst);
        tokio::task::yield_now().await;
    }
    done.store(true, Ordering::SeqCst);
    let mut reads = 0;
    for reader in readers {
        reads += reader.await.expect("reader task");
    }
    assert!(reads > 0);
    for leaf in ["0", "1"] {
        let lookup = cache.lookup::<u64>(&group, leaf).await;
        match lookup.value {
            Some(version) => assert_eq!(version, WRITES),
            None => assert_eq!(
                cache.fill(lookup.fill, &WRITES, LONG_TTL).await,
                aster_forge_cache::FillOutcome::Stored
            ),
        }
    }
}

/// Runs every scenario on caches from `cache`.
pub async fn run_all<F, Fut>(prefix: &str, cache: F)
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Arc<dyn CacheBackend>>,
{
    fills_and_reads(cache().await, prefix).await;
    namespaces_do_not_collide(cache().await, prefix).await;
    invalidation_is_nested_and_scoped(cache().await, prefix).await;
    backfill_after_invalidation_is_refused(cache().await, prefix).await;
    concurrent_misses_share_one_fill(cache().await, prefix).await;
    deletes_and_zero_ttl(cache().await, prefix).await;
    many_entries_go_with_one_invalidation(cache().await, prefix).await;
    reads_after_an_invalidation_are_never_older(cache().await, prefix).await;
}
