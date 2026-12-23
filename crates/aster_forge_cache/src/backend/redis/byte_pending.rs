//! Byte-key deletes Redis did not confirm, kept until a later one lands.
//!
//! A byte-key delete Redis never ran leaves the old value readable there until the key's TTL
//! expires (or until an explicit delete lands when the key has no TTL). The set keeps such keys
//! so this instance never reads Redis for them again (its own delete should have hidden the
//! value), and so a later operation can replay the `DEL`. A replay is safe only if it cannot follow a
//! newer successful write on this instance. Writers pin the record they found; a flush skips
//! pinned records, and a writer arriving after a snapshot waits for that batch only. Neither
//! the healthy path nor unrelated keys take an async lock or allocate a per-write entry.
//!
//! Unlike the group path there is no root to collapse into — byte keys are the product's
//! arbitrary strings — so past [`BYTE_PENDING_DELETES_CAP`] keys the oldest are evicted and the
//! loss is made visible (one `CacheEvent::ByteDeletesEvicted` per evicted key): an evicted key's
//! staleness window falls back to its Redis TTL when it has one (keys without a TTL can stay
//! readable until an explicit delete succeeds), counted instead of a silent resurface.

use aster_forge_logging::{FailureEdge, FailureRun, Recovery};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tokio::sync::Notify;

/// How many byte-key deletes are kept before the oldest is evicted.
pub(super) const BYTE_PENDING_DELETES_CAP: usize = 1024;

/// Only the pending table and writers own a record. All new references are taken under
/// the table mutex, so a snapshot can tell whether a write is using this exact generation.
pub(super) struct Delete {
    sequence: u64,
    deferred: AtomicBool,
}

impl Delete {
    pub(super) fn replay_deferred(&self) -> bool {
        self.deferred.swap(false, Ordering::Relaxed)
    }
}

type Batch = HashMap<Arc<[u8]>, u64>;

#[derive(Default)]
struct State {
    keys: HashMap<Arc<[u8]>, Arc<Delete>>,
    sequence: u64,
    // Keep the actual dispatched keys visible even if the bounded table evicts one.
    active: Option<Arc<Batch>>,
    evictions: FailureEdge,
}

pub(super) struct Snapshot<'a> {
    pending: &'a BytePendingDeletes,
    batch: Arc<Batch>,
}

impl Snapshot<'_> {
    pub(super) fn keys(&self) -> impl Iterator<Item = &[u8]> {
        self.batch.keys().map(AsRef::as_ref)
    }

    /// A new delete recorded during the DEL is a different generation and must stay kept.
    pub(super) fn settle(self) {
        let mut state = self.pending.state();
        state
            .keys
            .retain(|key, current| self.batch.get(key) != Some(&current.sequence));
        finish_removal(state);
    }
}

/// Change the warning edge with the table, but never call a subscriber under its mutex.
/// A partial replay is not recovery: a writer may still hold the last pending key.
fn finish_removal(state: MutexGuard<'_, State>) {
    let recovered = state.keys.is_empty() && state.evictions.recovered() == Recovery::RunEnded;
    drop(state);
    if recovered {
        aster_forge_logging::info!(
            operation = super::RedisOperation::Delete.as_str(),
            "redis cache byte deletes caught up"
        );
    }
}

impl Drop for Snapshot<'_> {
    fn drop(&mut self) {
        // Cancellation and errors release waiters too, without acknowledging any delete.
        // Finish notifying this batch before a new batch can register any waiters.
        let mut state = self.pending.state();
        state.active = None;
        self.pending.finished.notify_waiters();
    }
}

#[derive(Default)]
pub(super) struct BytePendingDeletes {
    state: Mutex<State>,
    finished: Notify,
}

impl BytePendingDeletes {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether `key` is kept: this instance's delete of it has not landed on Redis.
    pub(super) fn contains(&self, key: &[u8]) -> bool {
        self.state().keys.contains_key(key)
    }

    /// Pin before waiting: another flush cannot pick up this record between wakeup and write.
    /// Register the notification under the same lock that publishes/clears the active batch.
    pub(super) async fn begin_write(&self, key: &[u8]) -> Option<Arc<Delete>> {
        let (record, wait) = {
            let state = self.state();
            let wait = state
                .active
                .as_ref()
                .filter(|batch| batch.contains_key(key))
                .map(|_| self.finished.notified());
            (state.keys.get(key).cloned(), wait)
        };
        if let Some(wait) = wait {
            wait.await;
        }
        record
    }

    /// A successful write cancels exactly its pinned delete, never a newer record. A failed
    /// or cancelled write simply drops the pin and the delete becomes eligible again.
    pub(super) fn written(&self, key: &[u8], record: Option<Arc<Delete>>) {
        let Some(record) = record else { return };
        let mut state = self.state();
        if state
            .keys
            .get(key)
            .is_some_and(|current| Arc::ptr_eq(current, &record))
        {
            state.keys.remove(key);
            finish_removal(state);
        }
    }

    /// Keeps `keys`, and says how many of the oldest were evicted past the cap. The batch
    /// caller sorts and deduplicates oversized inputs in the Redis argument buffer.
    pub(super) fn record(&self, keys: &[impl AsRef<[u8]>]) -> Recorded {
        let overflow = keys.len().saturating_sub(BYTE_PENDING_DELETES_CAP);
        debug_assert!(overflow == 0 || keys.is_sorted_by(|a, b| a.as_ref() < b.as_ref()));
        let mut state = self.state();
        state.sequence = state.sequence.wrapping_add(1);
        let sequence = state.sequence;
        // A single generation newer than the whole table fills it. Count each displaced
        // key once, including overlaps with the portion of the batch we will not copy.
        let mut evicted = 0;
        if overflow != 0 {
            let displaced = state
                .keys
                .keys()
                .filter(|old| keys.binary_search_by(|key| key.as_ref().cmp(old)).is_err())
                .count();
            evicted = overflow.saturating_add(displaced);
            state.keys.clear();
        }
        for key in keys.iter().take(BYTE_PENDING_DELETES_CAP) {
            state.keys.insert(
                Arc::from(key.as_ref()),
                Arc::new(Delete {
                    sequence,
                    deferred: AtomicBool::new(false),
                }),
            );
        }
        if state.keys.len() > BYTE_PENDING_DELETES_CAP {
            // At most two tablefuls. Partition once rather than scanning for each victim.
            let mut ages: Vec<_> = state.keys.values().map(|record| record.sequence).collect();
            let (newer, cutoff, _) = ages
                .select_nth_unstable_by(BYTE_PENDING_DELETES_CAP, |left, right| right.cmp(left));
            let mut ties = newer.iter().filter(|seq| *seq == cutoff).count();
            state.keys.retain(|_, record| {
                if record.sequence == *cutoff && ties != 0 {
                    ties = ties.saturating_sub(1);
                    true
                } else {
                    record.sequence > *cutoff
                }
            });
            evicted = ages.len().saturating_sub(BYTE_PENDING_DELETES_CAP);
        }
        if evicted == 0 {
            Recorded::Kept
        } else {
            Recorded::Evicted(evicted, state.evictions.failed())
        }
    }

    /// At most one batch is in flight. No read waits for it: pending keys still use the
    /// shadow, and unrelated keys go straight to Redis. Never send an empty DEL.
    pub(super) fn snapshot(&self) -> Option<Snapshot<'_>> {
        let mut state = self.state();
        if state.active.is_some() || state.keys.is_empty() {
            return None;
        }
        let batch: Batch = state
            .keys
            .iter()
            .filter_map(|(key, record)| {
                if Arc::strong_count(record) == 1 {
                    Some((Arc::clone(key), record.sequence))
                } else {
                    record.deferred.store(true, Ordering::Relaxed);
                    None
                }
            })
            .collect();
        if batch.is_empty() {
            return None;
        }
        let batch = Arc::new(batch);
        state.active = Some(Arc::clone(&batch));
        Some(Snapshot {
            pending: self,
            batch,
        })
    }
}

/// What [`BytePendingDeletes::record`] did with the keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Recorded {
    /// Kept as they are.
    Kept,
    /// The set went over its cap and this many of the oldest keys were evicted.
    Evicted(usize, FailureRun),
}

#[cfg(test)]
mod tests;
