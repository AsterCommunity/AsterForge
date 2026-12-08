//! [`LockAwareClock`]: the test clock of lock-wait (D1) interleavings.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use aster_forge_utils::time::TimeSource;
use chrono::{DateTime, Utc};

/// A clock for lock-wait tests (feature `test-support`): it reads `while_held` until
/// [`Self::release`] and `after` from then on (whole Unix seconds), so the time a store records
/// shows which side of a lock it read the clock on, and it counts the reads made before the
/// release. A test holds a row lock in another transaction, starts the store operation (which
/// must wait), releases the clock, then the lock: a store that reads after its lock makes no read
/// while held and records `after`.
#[derive(Debug)]
pub struct LockAwareClock {
    while_held: i64,
    after: i64,
    held: AtomicBool,
    reads_while_held: AtomicUsize,
}

impl LockAwareClock {
    /// Reads `while_held` until [`Self::release`], `after` from then on (Unix seconds).
    #[must_use]
    pub const fn new(while_held: i64, after: i64) -> Self {
        Self {
            while_held,
            after,
            held: AtomicBool::new(true),
            reads_while_held: AtomicUsize::new(0),
        }
    }

    /// The lock is released: reads return `after` from now on.
    pub fn release(&self) {
        self.held.store(false, Ordering::SeqCst);
    }

    /// How many reads happened before [`Self::release`].
    #[must_use]
    pub fn reads_while_held(&self) -> usize {
        self.reads_while_held.load(Ordering::SeqCst)
    }
}

impl TimeSource for LockAwareClock {
    fn now(&self) -> DateTime<Utc> {
        let seconds = if self.held.load(Ordering::SeqCst) {
            self.reads_while_held.fetch_add(1, Ordering::SeqCst);
            self.while_held
        } else {
            self.after
        };
        DateTime::from_timestamp(seconds, 0).unwrap_or(DateTime::<Utc>::MIN_UTC)
    }
}
