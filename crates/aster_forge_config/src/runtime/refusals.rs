//! Which stored values the `read_*` helpers refused since a snapshot was loaded, so an invalid
//! value warns once per load, not once per read (#294).

use std::collections::HashSet;
use std::sync::{Arc, Mutex, PoisonError};

/// The keys whose stored value a reader refused, shared by every clone of one loaded snapshot.
///
/// A new load builds a new snapshot and so a new record; an `apply` or `remove` of a key forgets
/// that key, since its value changed. The record is bookkeeping for the log, not configuration:
/// it takes no part in a snapshot's equality.
#[derive(Debug, Default, Clone)]
pub(super) struct Refusals(Arc<Mutex<HashSet<String>>>);

impl Refusals {
    /// Records a refusal of `key`: `true` for the first since the load.
    pub(super) fn first(&self, key: &str) -> bool {
        let mut refused = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if refused.contains(key) {
            false
        } else {
            refused.insert(key.to_owned())
        }
    }

    /// Forgets `key`, whose stored value changed, so its next refusal warns again.
    pub(super) fn forget(&self, key: &str) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(key);
    }
}
