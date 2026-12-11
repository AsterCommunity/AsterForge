//! Group deletes Redis did not confirm, kept until a later one lands.
//!
//! An invalidation drops a generation key and a group delete drops entry keys. When Redis is
//! unavailable or refuses the `DEL`, the key is kept here, and every later group operation of
//! this instance first deletes what is kept: until that succeeds, the instance does not read
//! groups from Redis, so it never sees a value its own invalidation should have hidden. Deleting
//! a key again is harmless, so a `DEL` whose reply was lost is simply repeated.
//!
//! The set is bounded. Past [`PENDING_DELETES_CAP`] keys it collapses into the root generation of
//! each kept key: dropping a root invalidates everything under it, so nothing is lost, only more
//! is invalidated than asked. Roots are `&'static str` names chosen by code, so the collapsed set
//! is bounded by the program, never by input.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

/// How many keys are kept before they collapse into their roots.
pub(super) const PENDING_DELETES_CAP: usize = 1024;

/// A kept key: the root generation key that covers it, and the sequence number of its latest
/// recording.
struct Pending {
    root: Vec<u8>,
    sequence: u64,
}

#[derive(Default)]
struct State {
    keys: HashMap<Vec<u8>, Pending>,
    sequence: u64,
}

/// What a flush attempted: each key with the sequence it had.
pub(super) struct Snapshot(Vec<(Vec<u8>, u64)>);

impl Snapshot {
    pub(super) fn keys(&self) -> impl Iterator<Item = &[u8]> {
        self.0.iter().map(|(key, _)| key.as_slice())
    }
}

#[derive(Default)]
pub(super) struct PendingDeletes {
    state: Mutex<State>,
}

impl PendingDeletes {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.state().keys.is_empty()
    }

    /// Keeps `keys` (each with the root generation key that covers it), and says whether the set
    /// went over its cap and collapsed into roots.
    pub(super) fn record(&self, keys: Vec<(Vec<u8>, Vec<u8>)>) -> Recorded {
        let mut state = self.state();
        state.sequence = state.sequence.wrapping_add(1);
        let sequence = state.sequence;
        for (key, root) in keys {
            state.keys.insert(key, Pending { root, sequence });
        }
        if state.keys.len() <= PENDING_DELETES_CAP {
            return Recorded::Kept;
        }
        let roots: HashMap<Vec<u8>, Pending> = state
            .keys
            .drain()
            .map(|(_, pending)| {
                let root = pending.root;
                (root.clone(), Pending { root, sequence })
            })
            .collect();
        state.keys = roots;
        Recorded::CollapsedToRoots
    }

    /// Everything kept, to delete together with the next group delete.
    pub(super) fn snapshot(&self) -> Snapshot {
        Snapshot(
            self.state()
                .keys
                .iter()
                .map(|(key, pending)| (key.clone(), pending.sequence))
                .collect(),
        )
    }

    /// Forgets what a successful `DEL` removed. A key recorded again since the snapshot stays:
    /// its newer delete may have run after the `DEL`. Says whether anything is left.
    pub(super) fn settle(&self, deleted: &Snapshot) -> Settled {
        let mut state = self.state();
        for (key, sequence) in &deleted.0 {
            if state
                .keys
                .get(key)
                .is_some_and(|pending| pending.sequence == *sequence)
            {
                state.keys.remove(key);
            }
        }
        if state.keys.is_empty() {
            Settled::Empty
        } else {
            Settled::KeysLeft
        }
    }
}

/// What [`PendingDeletes::record`] did with the keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Recorded {
    /// Kept as they are.
    Kept,
    /// The set went over its cap: every kept key was replaced by its root group.
    CollapsedToRoots,
}

/// What [`PendingDeletes::settle`] left.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Settled {
    /// Nothing: every kept delete has run.
    Empty,
    /// Keys recorded again since the snapshot.
    KeysLeft,
}

#[cfg(test)]
mod tests;
