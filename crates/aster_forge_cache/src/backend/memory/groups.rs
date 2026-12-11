//! Cache groups in process memory: the memory backend's, and the Redis backend's fallback.
//!
//! Two moka caches beside the byte cache, so no byte-API key can reach a group entry:
//! `generations` maps each level of a group to its current generation, `entries` maps each entry
//! to its slot (a value, or the miss marker a lookup leaves for its fill). Every write to either
//! goes through moka's per-key `and_compute_with`, because its plain `insert` and `remove` take no
//! key lock and would interleave with a compute that read the old state (an invalidation undone
//! by a concurrent extension of the same generation).
//!
//! Generations and versions come from one counter per store, so they never repeat while the
//! process lives, and a restart loses every entry with them. A slot's tag starts with the store's
//! epoch, which [`GroupStore::clear`] advances: nothing written before a clear is visible after it.

use crate::FillOutcome;
use crate::group::{CacheGroup, FILL_WINDOW, FillGuard, GroupFill, GroupLookup, MemoryFill};
use moka::future::Cache;
use moka::ops::compute::Op;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Byte budget of the group entries, beside the byte cache's own.
const GROUP_ENTRIES_MAX_BYTES: u64 = 64 * 1024 * 1024;
/// Byte budget of the generations. Evicting one only costs misses: its successor is new.
const GROUP_GENERATIONS_MAX_BYTES: u64 = 8 * 1024 * 1024;

trait Expiring {
    fn expires_at(&self) -> Instant;
}

/// moka's per-entry expiry from the value's absolute deadline, as the byte cache does.
struct AbsoluteExpiry;

impl<K, V: Expiring> moka::Expiry<K, V> for AbsoluteExpiry {
    fn expire_after_create(&self, _key: &K, value: &V, created_at: Instant) -> Option<Duration> {
        Some(value.expires_at().saturating_duration_since(created_at))
    }

    fn expire_after_update(
        &self,
        _key: &K,
        value: &V,
        updated_at: Instant,
        _duration_until_expiry: Option<Duration>,
    ) -> Option<Duration> {
        Some(value.expires_at().saturating_duration_since(updated_at))
    }
}

#[derive(Clone, Copy)]
struct Generation {
    value: u64,
    expires_at: Instant,
}

impl Expiring for Generation {
    fn expires_at(&self) -> Instant {
        self.expires_at
    }
}

/// An entry's slot: a value, or (`value: None`) the marker of a lookup that missed.
#[derive(Clone)]
struct Slot {
    tag: Arc<[u64]>,
    version: u64,
    value: Option<Arc<Vec<u8>>>,
    expires_at: Instant,
}

impl Expiring for Slot {
    fn expires_at(&self) -> Instant {
        self.expires_at
    }
}

fn live<V: Expiring>(value: &V) -> bool {
    value.expires_at() > Instant::now()
}

fn deadline(after: Duration) -> Instant {
    let now = Instant::now();
    now.checked_add(after).unwrap_or(now)
}

fn weight(key: &[u8], value_bytes: usize) -> u32 {
    u32::try_from(key.len().saturating_add(value_bytes)).unwrap_or(u32::MAX)
}

pub(crate) struct GroupStore {
    /// Tells this store's fills from another's.
    id: u64,
    epoch: AtomicU64,
    sequence: AtomicU64,
    default_ttl: u64,
    generations: Cache<Box<[u8]>, Generation>,
    entries: Cache<Box<[u8]>, Slot>,
}

impl GroupStore {
    pub(crate) fn new(default_ttl: u64) -> Self {
        Self {
            id: rand::random(),
            epoch: AtomicU64::new(0),
            sequence: AtomicU64::new(0),
            default_ttl,
            generations: Cache::<Box<[u8]>, Generation>::builder()
                .max_capacity(GROUP_GENERATIONS_MAX_BYTES)
                .weigher(|key, _| weight(key, 32))
                .expire_after(AbsoluteExpiry)
                .build(),
            entries: Cache::<Box<[u8]>, Slot>::builder()
                .max_capacity(GROUP_ENTRIES_MAX_BYTES)
                .weigher(|key, slot| {
                    let tag_bytes = slot.tag.len().saturating_mul(8);
                    let value_bytes = slot.value.as_ref().map_or(0, |value| value.len());
                    weight(
                        key,
                        tag_bytes.saturating_add(value_bytes).saturating_add(32),
                    )
                })
                .expire_after(AbsoluteExpiry)
                .build(),
        }
    }

    fn next(&self) -> u64 {
        self.sequence
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1)
    }

    /// The level's live generation, or a new one lasting [`FILL_WINDOW`].
    async fn generation(&self, level: &[u8]) -> u64 {
        let fresh = self.next();
        let mut current = fresh;
        self.generations
            .entry(Box::from(level))
            .and_compute_with(|entry| {
                let op = match entry.map(moka::Entry::into_value).filter(live) {
                    Some(existing) => {
                        current = existing.value;
                        Op::Nop
                    }
                    None => Op::Put(Generation {
                        value: fresh,
                        expires_at: deadline(FILL_WINDOW),
                    }),
                };
                std::future::ready(op)
            })
            .await;
        current
    }

    /// Keeps the level's generation `value` live until at least `until`; a generation that was
    /// replaced or dropped in the meantime is left alone.
    async fn extend(&self, level: &[u8], value: u64, until: Instant) {
        self.generations
            .entry(Box::from(level))
            .and_compute_with(|entry| {
                let op = match entry.map(moka::Entry::into_value).filter(live) {
                    Some(existing) if existing.value == value && existing.expires_at < until => {
                        Op::Put(Generation {
                            value,
                            expires_at: until,
                        })
                    }
                    _ => Op::Nop,
                };
                std::future::ready(op)
            })
            .await;
    }

    /// The current epoch: what [`clear`](Self::clear) advances.
    pub(crate) fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    /// A lookup tagged with `epoch`, which the caller read before deciding to use this store: a
    /// [`clear`](Self::clear) in between makes its slot invisible and its fill refuse, so a
    /// lookup that straddles the clear cannot leave a value behind it.
    pub(crate) async fn lookup(&self, group: &CacheGroup, leaf: &str, epoch: u64) -> GroupLookup {
        let levels: Box<[Box<[u8]>]> = group.levels().map(Box::from).collect();
        let mut tag = Vec::with_capacity(levels.len().saturating_add(1));
        tag.push(epoch);
        for level in &levels {
            tag.push(self.generation(level).await);
        }
        let tag: Arc<[u64]> = Arc::from(tag);
        let entry: Box<[u8]> = group.entry(leaf).into_boxed_slice();
        let marker = self.next();
        let mut seen = (marker, None);
        self.entries
            .entry(entry.clone())
            .and_compute_with(|current| {
                let current = current
                    .map(moka::Entry::into_value)
                    .filter(|slot| live(slot) && slot.tag == tag);
                let op = match current {
                    // A value, or another lookup's marker: share it, so concurrent misses do
                    // not keep voiding each other's fills.
                    Some(slot) => {
                        seen = (slot.version, slot.value);
                        Op::Nop
                    }
                    None => Op::Put(Slot {
                        tag: Arc::clone(&tag),
                        version: marker,
                        value: None,
                        expires_at: deadline(FILL_WINDOW),
                    }),
                };
                std::future::ready(op)
            })
            .await;
        let (version, value) = seen;
        if value.is_none() {
            // The fill must find these generations still live.
            let until = deadline(FILL_WINDOW);
            for (level, generation) in levels.iter().zip(tag.iter().skip(1)) {
                self.extend(level, *generation, until).await;
            }
        }
        GroupLookup {
            value: value.map(Arc::unwrap_or_clone),
            fill: GroupFill(FillGuard::Memory(MemoryFill {
                store: self.id,
                entry,
                levels,
                tag,
                version,
            })),
        }
    }

    /// See [`crate::CacheBackend::fill_in_group`].
    pub(crate) async fn fill(
        &self,
        fill: GroupFill,
        value: Vec<u8>,
        ttl_secs: Option<u64>,
    ) -> FillOutcome {
        let FillGuard::Memory(fill) = fill.0 else {
            return FillOutcome::NotStored;
        };
        if fill.store != self.id || fill.tag.first() != Some(&self.epoch()) {
            return FillOutcome::NotStored;
        }
        for (level, expected) in fill.levels.iter().zip(fill.tag.iter().skip(1)) {
            let current = self
                .generations
                .get(level.as_ref())
                .await
                .filter(live)
                .map(|generation| generation.value);
            if current != Some(*expected) {
                return FillOutcome::NotStored;
            }
        }
        let ttl = Duration::from_secs(ttl_secs.unwrap_or(self.default_ttl));
        let version = self.next();
        let mut stored = None;
        let tag = Arc::clone(&fill.tag);
        self.entries
            .entry(fill.entry)
            .and_compute_with(|current| {
                let unchanged = current.map(moka::Entry::into_value).is_some_and(|slot| {
                    live(&slot) && slot.tag == tag && slot.version == fill.version
                });
                let op = if !unchanged {
                    Op::Nop
                } else if ttl.is_zero() {
                    // Expires at once: the entry is gone, like `set_bytes` with a zero TTL.
                    Op::Remove
                } else {
                    let expires_at = deadline(ttl);
                    stored = Some(expires_at);
                    Op::Put(Slot {
                        tag,
                        version,
                        value: Some(Arc::new(value)),
                        expires_at,
                    })
                };
                std::future::ready(op)
            })
            .await;
        let Some(expires_at) = stored else {
            return FillOutcome::NotStored;
        };
        // Generations outlive every entry tagged with them, so a hot group is never dropped
        // under its live entries.
        for (level, generation) in fill.levels.iter().zip(fill.tag.iter().skip(1)) {
            self.extend(level, *generation, expires_at).await;
        }
        FillOutcome::Stored
    }

    pub(crate) async fn delete(&self, group: &CacheGroup, leaves: &[&str]) {
        for leaf in leaves {
            self.entries
                .entry(group.entry(leaf).into_boxed_slice())
                .and_compute_with(|_| std::future::ready(Op::Remove))
                .await;
        }
    }

    pub(crate) async fn invalidate(&self, group: &CacheGroup) {
        self.generations
            .entry(Box::from(group.own_level()))
            .and_compute_with(|_| std::future::ready(Op::Remove))
            .await;
    }

    /// Makes every entry written so far invisible, and every fill issued so far refuse.
    #[cfg(feature = "redis")]
    pub(crate) fn clear(&self) {
        self.epoch.fetch_add(1, Ordering::AcqRel);
        self.generations.invalidate_all();
        self.entries.invalidate_all();
    }
}

#[cfg(test)]
mod tests;
