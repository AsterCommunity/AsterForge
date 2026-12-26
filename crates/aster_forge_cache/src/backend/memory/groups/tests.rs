use super::{GroupStore, Slot, deadline};
use crate::CacheGroup;
use crate::FillOutcome;
use crate::group::{FillGuard, GroupLookup};
use std::sync::Arc;
use std::time::Duration;

async fn filled(store: &GroupStore, group: &CacheGroup, leaf: &str, value: &[u8]) {
    let lookup = store.lookup(group, leaf, store.epoch()).await;
    assert_eq!(
        store.fill(lookup.fill, value.to_vec(), Some(600)).await,
        FillOutcome::Stored
    );
}

async fn slot_count(store: &GroupStore) -> u64 {
    store.entries.run_pending_tasks().await;
    store.entries.entry_count()
}

/// An invalidation drops one generation and visits no entry: the slots are all still there, and
/// none of them is visible.
#[tokio::test]
async fn invalidation_touches_no_entry() {
    let store = GroupStore::new(600);
    let group = CacheGroup::new("many").child("a");
    for index in 0..1_000 {
        filled(&store, &group, &index.to_string(), b"value").await;
    }
    assert_eq!(slot_count(&store).await, 1_000);
    store.invalidate(&group).await;
    assert_eq!(slot_count(&store).await, 1_000);
    for index in (0..1_000).step_by(111) {
        assert_eq!(
            store
                .lookup(&group, &index.to_string(), store.epoch())
                .await
                .value,
            None
        );
    }
}

/// A generation that disappears (moka evicted it) is replaced by a new one, which no old entry
/// carries: a miss, never the old value.
#[tokio::test]
async fn an_evicted_generation_is_a_miss() {
    let store = GroupStore::new(600);
    let group = CacheGroup::new("evicted").child("a");
    filled(&store, &group, "x", b"old").await;
    let level: Box<[u8]> = Box::from(group.own_level());
    let before = store.generations.get(&level).await.unwrap().value;
    store.generations.invalidate(&level).await;
    assert_eq!(store.lookup(&group, "x", store.epoch()).await.value, None);
    let after = store.generations.get(&level).await.unwrap().value;
    assert!(after > before);
}

/// The race a fill can lose without a lock: it checked the generations, an invalidation ran,
/// then it wrote its slot under the old tag. The slot is there, and no lookup sees it.
#[tokio::test]
async fn a_slot_written_under_an_old_tag_is_invisible() {
    let store = GroupStore::new(600);
    let group = CacheGroup::new("race");
    let lookup = store.lookup(&group, "x", store.epoch()).await;
    let FillGuard::Memory(fill) = lookup.fill.0 else {
        panic!("a memory fill");
    };
    store.invalidate(&group).await;
    store
        .entries
        .insert(
            fill.entry.clone(),
            Slot {
                tag: Arc::clone(&fill.tag),
                version: 7,
                value: Some(Arc::new(b"stale".to_vec())),
                expires_at: deadline(Duration::from_mins(10)),
            },
        )
        .await;
    assert_eq!(store.lookup(&group, "x", store.epoch()).await.value, None);
}

/// After a clear nothing written before is visible, and no fill issued before lands.
#[cfg(feature = "redis")]
#[tokio::test]
async fn a_clear_voids_entries_and_fills() {
    let store = GroupStore::new(600);
    let group = CacheGroup::new("clear");
    filled(&store, &group, "x", b"old").await;
    let pending = store.lookup(&group, "y", store.epoch()).await;
    store.clear();
    assert_eq!(
        store.fill(pending.fill, b"late".to_vec(), Some(600)).await,
        FillOutcome::NotStored
    );
    assert_eq!(store.lookup(&group, "x", store.epoch()).await.value, None);
    assert_eq!(store.lookup(&group, "y", store.epoch()).await.value, None);
    filled(&store, &group, "x", b"new").await;
    assert_eq!(
        store.lookup(&group, "x", store.epoch()).await.value,
        Some(b"new".to_vec())
    );
}

/// A fill lands only in the store that issued it; a detached fill lands nowhere.
#[tokio::test]
async fn fills_from_elsewhere_store_nothing() {
    let left = GroupStore::new(600);
    let right = GroupStore::new(600);
    let group = CacheGroup::new("stores");
    // Same counters on both sides, so only the store id tells the fills apart.
    let from_left = left.lookup(&group, "x", left.epoch()).await;
    let on_right = right.lookup(&group, "x", right.epoch()).await;
    assert_eq!(
        right
            .fill(from_left.fill, b"left".to_vec(), Some(600))
            .await,
        FillOutcome::NotStored
    );
    assert_eq!(
        left.fill(GroupLookup::uncached().fill, b"none".to_vec(), Some(600))
            .await,
        FillOutcome::NotStored
    );
    assert_eq!(
        right
            .fill(on_right.fill, b"right".to_vec(), Some(600))
            .await,
        FillOutcome::Stored
    );
    assert_eq!(left.lookup(&group, "x", left.epoch()).await.value, None);
}

/// The default TTL applies to a fill without one, and an entry expires with its TTL while its
/// generation stays.
#[tokio::test]
async fn fills_take_the_default_ttl_and_expire() {
    let store = GroupStore::new(1);
    let group = CacheGroup::new("ttl");
    let lookup = store.lookup(&group, "x", store.epoch()).await;
    assert_eq!(
        store.fill(lookup.fill, b"short".to_vec(), None).await,
        FillOutcome::Stored
    );
    assert_eq!(
        store.lookup(&group, "x", store.epoch()).await.value,
        Some(b"short".to_vec())
    );
    // moka's expiration clock is real time, so this test must really wait.
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    let lookup = store.lookup(&group, "x", store.epoch()).await;
    assert_eq!(lookup.value, None);
    assert_eq!(
        store.fill(lookup.fill, b"again".to_vec(), Some(600)).await,
        FillOutcome::Stored
    );
}

/// A fill extends every level's generation to the entry's expiry, and never shortens it.
#[tokio::test]
async fn generations_outlive_their_entries() {
    let store = GroupStore::new(600);
    let group = CacheGroup::new("lifetimes").child("a");
    filled(&store, &group, "x", b"long").await;
    for level in group.levels() {
        let generation = store.generations.get(level).await.unwrap();
        let remaining = generation
            .expires_at
            .saturating_duration_since(std::time::Instant::now());
        assert!(remaining > Duration::from_secs(590), "{remaining:?}");
    }
    let lookup = store.lookup(&group, "y", store.epoch()).await;
    assert_eq!(
        store.fill(lookup.fill, b"short".to_vec(), Some(5)).await,
        FillOutcome::Stored
    );
    let generation = store.generations.get(group.own_level()).await.unwrap();
    assert!(
        generation
            .expires_at
            .saturating_duration_since(std::time::Instant::now())
            > Duration::from_secs(590)
    );
}

/// A cloned `GroupFill` compares the same guard as the original: the first fill from either
/// copy stores the value, and the second one stores nothing because the entry's version moved
/// with the first fill. Both copies still refuse after an invalidation.
#[tokio::test]
async fn a_cloned_group_fill_is_the_same_guard() {
    let store = GroupStore::new(600);
    let group = CacheGroup::new("cloned").child("a");

    let lookup = store.lookup(&group, "x", store.epoch()).await;
    let copies = (lookup.fill.clone(), lookup.fill);
    assert_eq!(
        store.fill(copies.0, b"first".to_vec(), Some(600)).await,
        FillOutcome::Stored
    );
    assert_eq!(
        store.fill(copies.1, b"second".to_vec(), Some(600)).await,
        FillOutcome::NotStored,
        "the second fill from the same lookup loses the compare-and-set"
    );
    assert_eq!(
        store.lookup(&group, "x", store.epoch()).await.value,
        Some(b"first".to_vec())
    );

    let lookup = store.lookup(&group, "y", store.epoch()).await;
    let copy = lookup.fill.clone();
    store.invalidate(&group).await;
    for fill in [lookup.fill, copy] {
        assert_eq!(
            store.fill(fill, b"late".to_vec(), Some(600)).await,
            FillOutcome::NotStored,
            "a copy issued before the invalidation stores nothing"
        );
    }
}
