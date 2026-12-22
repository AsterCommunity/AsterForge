//! Byte-key deletes Redis did not confirm, kept until a later one lands.
//!
//! A byte-key delete Redis never ran leaves the old value readable there until the key's TTL
//! expires (or until an explicit delete lands when the key has no TTL). The set keeps such keys
//! so this instance never reads Redis for them again (its own delete should have hidden the
//! value), and so a later operation replays the `DEL`: replaying a delete is harmless, so one
//! whose reply was lost is simply repeated.
//!
//! Unlike the group path there is no root to collapse into — byte keys are the product's
//! arbitrary strings — so past [`BYTE_PENDING_DELETES_CAP`] keys the oldest are evicted and the
//! loss is made visible (one `CacheEvent::ByteDeletesEvicted` per evicted key): an evicted key's
//! staleness window falls back to its Redis TTL when it has one (keys without a TTL can stay
//! readable until an explicit delete succeeds), counted instead of a silent resurface.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

/// How many byte-key deletes are kept before the oldest is evicted.
pub(super) const BYTE_PENDING_DELETES_CAP: usize = 1024;

#[derive(Default)]
struct State {
    keys: HashMap<Vec<u8>, u64>,
    sequence: u64,
}

/// What a flush attempted: each key with the sequence it had.
pub(super) struct Snapshot(Vec<(Vec<u8>, u64)>);

impl Snapshot {
    pub(super) fn keys(&self) -> impl Iterator<Item = &[u8]> {
        self.0.iter().map(|(key, _)| key.as_slice())
    }

    /// Whether the snapshot holds no keys to replay: `DEL` with no arguments is a Redis command
    /// error, so an empty snapshot must not reach Redis.
    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

#[derive(Default)]
pub(super) struct BytePendingDeletes {
    state: Mutex<State>,
}

impl BytePendingDeletes {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether `key` is kept: this instance's delete of it has not landed on Redis.
    pub(super) fn contains(&self, key: &[u8]) -> bool {
        self.state().keys.contains_key(key)
    }

    /// The current record sequence; a write captures it when it starts so its completion only
    /// cancels deletes recorded before it.
    pub(super) fn sequence(&self) -> u64 {
        self.state().sequence
    }

    /// Forgets `key` only when its kept delete was recorded at or before `sequence`: a delete
    /// recorded while the write was in flight is newer and must still replay.
    pub(super) fn remove_recorded_up_to(&self, key: &[u8], sequence: u64) {
        let mut state = self.state();
        if state
            .keys
            .get(key)
            .is_some_and(|recorded| *recorded <= sequence)
        {
            state.keys.remove(key);
        }
    }

    /// Keeps `keys`, and says how many of the oldest were evicted past the cap.
    pub(super) fn record(&self, keys: &[Vec<u8>]) -> Recorded {
        let mut state = self.state();
        state.sequence = state.sequence.wrapping_add(1);
        let sequence = state.sequence;
        for key in keys {
            state.keys.insert(key.clone(), sequence);
        }
        let excess = state.keys.len().saturating_sub(BYTE_PENDING_DELETES_CAP);
        let mut evicted = 0_usize;
        while evicted < excess {
            let oldest = state
                .keys
                .iter()
                .min_by_key(|(_, sequence)| *sequence)
                .map(|(key, _)| key.clone());
            let Some(oldest) = oldest else {
                break;
            };
            state.keys.remove(&oldest);
            evicted = evicted.saturating_add(1);
        }
        if evicted == 0 {
            Recorded::Kept
        } else {
            Recorded::Evicted(evicted)
        }
    }

    /// Everything kept, to delete together with the next byte-key operation.
    pub(super) fn snapshot(&self) -> Snapshot {
        Snapshot(
            self.state()
                .keys
                .iter()
                .map(|(key, pending)| (key.clone(), *pending))
                .collect(),
        )
    }

    /// Forgets what a successful `DEL` removed. A key recorded again since the snapshot stays:
    /// its newer delete may have run after the `DEL`.
    pub(super) fn settle(&self, deleted: &Snapshot) {
        let mut state = self.state();
        for (key, sequence) in &deleted.0 {
            if state
                .keys
                .get(key)
                .is_some_and(|stored| *stored == *sequence)
            {
                state.keys.remove(key);
            }
        }
    }
}

/// What [`BytePendingDeletes::record`] did with the keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Recorded {
    /// Kept as they are.
    Kept,
    /// The set went over its cap and this many of the oldest keys were evicted.
    Evicted(usize),
}

#[cfg(test)]
mod tests;
