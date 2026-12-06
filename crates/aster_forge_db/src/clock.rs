//! [`StoreClock`]: how a Forge store reads the wall clock, and only after its lock (#286).
//!
//! A store method that locks a row and then checks time (an expiry, a cooldown, a claim
//! deadline) must read the clock **after** the lock is held ("D1"): a reading taken before it
//! misses the time spent waiting for the lock, so an insert would stamp a stale time and lose
//! part of its lifetime, and a consumption would compare a stale `now` against `expires_at` and
//! accept a row that expired while it waited.
//!
//! The rule is in the types. A store holds a [`StoreClock`], which it gets only from
//! [`Verified::into_parts`](crate::schema::Verified::into_parts) when it is assembled (the
//! product's clock, set once on [`ForgeReady`](crate::schema::ForgeReady)), never a
//! [`Clock`]. A [`StoreClock`] reads only:
//!
//! - [`StoreClock::now`], given a [`Held`] lock witness: a [`Locked`](crate::lock::Locked) row
//!   from a locking read or an ensure-and-lock ([`ensure_locked`](crate::lock::ensure_locked));
//! - [`Inserted::stamp`](crate::lock::Inserted::stamp), for a row the transaction just inserted;
//! - [`StoreClock::now_unlocked`], for a reading no lock precedes, with the [`WaitBound`] that
//!   names what the statements after it may wait for.
//!
//! So a reading moved above its lock no longer compiles:
//!
//! ```compile_fail,E0061
//! use aster_forge_db::clock::StoreClock;
//! fn before_the_lock(clock: &StoreClock) {
//!     let _ = clock.now();
//! }
//! ```
//!
//! ```compile_fail,E0277
//! use aster_forge_db::clock::StoreClock;
//! fn without_a_witness(clock: &StoreClock, row: &u32) {
//!     let _ = clock.now(row);
//! }
//! ```
//!
//! and there is no way back to the clock inside it:
//!
//! ```compile_fail,E0616
//! use aster_forge_db::clock::StoreClock;
//! fn inner(clock: &StoreClock) {
//!     let _ = &clock.0;
//! }
//! ```
//!
//! Products never hold a [`StoreClock`]; their own clock reads are not affected.

use std::sync::Arc;

use aster_forge_utils::time::{Clock, SystemClock, TimestampProblem, stored_now};
use chrono::{DateTime, Utc};

use crate::lock::Held;

#[cfg(any(test, feature = "test-support"))]
mod lock_aware;
#[cfg(any(test, feature = "test-support"))]
pub use lock_aware::LockAwareClock;

/// The clock of a Forge store: the product's [`Clock`], readable only after a lock (see the
/// [module documentation](self)). Every reading is in stored form ([`stored_now`]: microseconds,
/// within the range every backend stores, not before the Unix epoch).
///
/// Cloning shares the clock. There is no public constructor, no `Deref` and no accessor for the
/// clock inside.
#[derive(Clone)]
pub struct StoreClock(Arc<dyn Clock>);

impl StoreClock {
    pub(crate) fn new(clock: Arc<dyn Clock>) -> Self {
        Self(clock)
    }

    /// The production clock, [`SystemClock`].
    pub(crate) fn system() -> Self {
        Self(Arc::new(SystemClock))
    }

    /// The current time, read while `_held` proves a lock that was already taken: any wait for it
    /// is behind this reading.
    ///
    /// # Errors
    ///
    /// The [`TimestampProblem`] of a reading no backend stores ([`stored_now`]): before the Unix
    /// epoch, after [`LATEST_STORABLE`](aster_forge_utils::time::LATEST_STORABLE), or inside a
    /// leap second (a [`Clock`] that breaks its contract). Stores wrap it in their own clock
    /// error.
    pub fn now(&self, _held: &impl Held) -> Result<DateTime<Utc>, TimestampProblem> {
        self.read()
    }

    /// The current time where no lock precedes the reading: a plain read, a cleanup, a fenced
    /// single statement, or a reading after a commit. `_bound` names, in code, what the
    /// statements after the reading may still wait for, so the reading can be that much older
    /// than the write it dates.
    ///
    /// # Errors
    ///
    /// As [`Self::now`].
    pub fn now_unlocked(&self, _bound: WaitBound) -> Result<DateTime<Utc>, TimestampProblem> {
        self.read()
    }

    /// The one reading of the clock, for [`Self::now`], [`Self::now_unlocked`] and
    /// [`Inserted::stamp`](crate::lock::Inserted::stamp).
    pub(crate) fn read(&self) -> Result<DateTime<Utc>, TimestampProblem> {
        stored_now(&*self.0)
    }
}

impl std::fmt::Debug for StoreClock {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("StoreClock(..)")
    }
}

/// What the statements after an unlocked reading ([`StoreClock::now_unlocked`]) may wait for.
/// The reading is older than the write it dates by at most that wait, so the comparison it
/// feeds must stay correct when the reading is stale by it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum WaitBound {
    /// Nothing: a plain read (`PostgreSQL` and `MySQL` reads never wait for row locks, and a
    /// read on `SQLite` does not wait for the writer), a reading taken after the work it dates
    /// committed, or the start of an operation that locks nothing.
    NoLock,
    /// The row locks that transactions of the named kind (`"an auth flow transaction"`) hold:
    /// a statement after the reading may wait for one of them to end, at most for that
    /// transaction's duration. A cleanup that deletes rows expired by the reading stays correct:
    /// the wait only makes it delete less.
    RowLocksOf(&'static str),
}

#[cfg(test)]
mod tests;
