//! [`Clock`]: the one way Forge and products read the wall clock, and only after their locks
//! (#286, #404).
//!
//! A write that locks a row and then checks time (an expiry, a cooldown, a claim deadline, a
//! session) must read the clock **after** the lock is held ("D1"): a reading taken before it
//! misses the time spent waiting for the lock, so an insert would stamp a stale time and lose
//! part of its lifetime, and a consumption would compare a stale `now` against `expires_at` and
//! accept a row that expired while it waited.
//!
//! The rule is in the types, for Forge stores and products alike. A product wraps its
//! [`TimeSource`] once at startup ([`Clock::new`]), hands a clone to
//! [`ForgeReady::with_clock`](crate::schema::ForgeReady::with_clock) (every store built from it
//! gets that clock from [`Verified::into_parts`](crate::schema::Verified::into_parts)) and keeps
//! another for its own reads. A [`Clock`] reads only:
//!
//! - [`Clock::now`], given a [`Held`] lock witness: a [`Locked`](crate::lock::Locked) row from a
//!   locking read or an ensure-and-lock ([`ensure_locked`](crate::lock::ensure_locked)), also one a
//!   store hands out mapped to its own type ([`Locked::map`](crate::lock::Locked::map));
//! - [`Inserted::stamp`](crate::lock::Inserted::stamp), for a row the transaction just inserted;
//! - [`Clock::now_unlocked`], for a reading no lock precedes, with the [`WaitBound`] that names
//!   what the statements after it may wait for.
//!
//! Reading the [`TimeSource`] directly is refused by the shared clippy contract
//! (`aster_forge_utils::time::TimeSource::now`), in products without exception. A function that
//! takes a lock takes `&Clock` and reads after the lock; only pure functions take a `DateTime`.
//! A trait a product implements is handed durations, never a reading, and its implementation reads
//! its own [`Clock`] after its locks.
//!
//! A reading moved above its lock no longer compiles:
//!
//! ```compile_fail,E0061
//! use aster_forge_db::clock::Clock;
//! fn before_the_lock(clock: &Clock) {
//!     let _ = clock.now();
//! }
//! ```
//!
//! ```compile_fail,E0277
//! use aster_forge_db::clock::Clock;
//! fn without_a_witness(clock: &Clock, row: &u32) {
//!     let _ = clock.now(row);
//! }
//! ```
//!
//! and there is no way back to the source inside it:
//!
//! ```compile_fail,E0616
//! use aster_forge_db::clock::Clock;
//! fn inner(clock: &Clock) {
//!     let _ = &clock.0;
//! }
//! ```

use std::sync::Arc;

use aster_forge_utils::time::{SystemClock, TimeSource, TimestampProblem, storable};
use chrono::{DateTime, Utc};

use crate::lock::Held;

#[cfg(any(test, feature = "test-support"))]
mod lock_aware;
#[cfg(any(test, feature = "test-support"))]
pub use lock_aware::LockAwareClock;

/// The wall clock as Forge and products read it: a [`TimeSource`], readable only after a lock
/// or with a named [`WaitBound`] (see the [module documentation](self)). Every reading is in
/// stored form: microseconds, within the range every backend stores, not before the Unix epoch.
///
/// Cloning shares the source. There is no `Deref` and no accessor for the source inside.
#[derive(Clone)]
pub struct Clock(Arc<dyn TimeSource>);

impl Clock {
    /// The clock reading `source`: [`SystemClock`] in production, `ManualClock` in tests. Build
    /// it once at startup and share clones of it (with `ForgeReady::with_clock` and the product's
    /// own state), so the whole process reads one source.
    #[must_use]
    pub fn new(source: Arc<dyn TimeSource>) -> Self {
        Self(source)
    }

    /// The production clock, [`SystemClock`]: what a [`ForgeReady`](crate::schema::ForgeReady)
    /// carries until `with_clock` replaces it.
    pub(crate) fn system() -> Self {
        Self(Arc::new(SystemClock))
    }

    /// The current time, read while `_held` proves a lock that was already taken: any wait for it
    /// is behind this reading.
    ///
    /// # Errors
    ///
    /// The [`TimestampProblem`] of a reading no backend stores: before the Unix epoch, after
    /// [`LATEST_STORABLE`](aster_forge_utils::time::LATEST_STORABLE), or inside a leap second (a
    /// [`TimeSource`] that breaks its contract). Callers wrap it in their own clock error.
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

    /// The one reading of the source, for [`Self::now`], [`Self::now_unlocked`] and
    /// [`Inserted::stamp`](crate::lock::Inserted::stamp): [`storable`], and not before the Unix
    /// epoch.
    ///
    /// A [`TimeSource`] already reads whole microseconds outside any leap second, so this refuses
    /// only a reading outside the stored range (a host clock beyond the year 9999), one inside a
    /// leap second (a source that breaks its contract; sub-microsecond digits are only truncated)
    /// and one before 1970: Forge stores mark rows that were never used or are already expired
    /// with the epoch, and convert readings to Unix seconds (TOTP steps), so a host clock before
    /// it is misconfigured.
    pub(crate) fn read(&self) -> Result<DateTime<Utc>, TimestampProblem> {
        #[expect(
            clippy::disallowed_methods,
            reason = "the one read of the time source behind Clock::now, now_unlocked and Inserted::stamp (#404)"
        )]
        let reading = self.0.now();
        let now = storable(reading)?;
        if now < DateTime::UNIX_EPOCH {
            return Err(TimestampProblem::BeforeUnixEpoch);
        }
        Ok(now)
    }
}

impl std::fmt::Debug for Clock {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Clock(..)")
    }
}

/// What the statements after an unlocked reading ([`Clock::now_unlocked`]) may wait for.
/// The reading is older than the write it dates by at most that wait, so the comparison it
/// feeds must stay correct when the reading is stale by it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum WaitBound {
    /// Nothing: a plain read (`PostgreSQL` and `MySQL` reads never wait for row locks, and a
    /// read on `SQLite` does not wait for the writer), a statement that skips locked rows
    /// (`SKIP LOCKED`) instead of waiting, a reading taken after the work it dates committed, the
    /// start of an operation that locks nothing, or a value that leaves the database (a response
    /// or display time, a time a peer checks, a diagnostic).
    NoLock,
    /// The row locks that transactions of the named kind (`"an auth flow transaction"`) hold:
    /// a statement after the reading may wait for one of them to end, at most for that
    /// transaction's duration. A cleanup that deletes rows expired by the reading stays correct:
    /// the wait only makes it delete less.
    RowLocksOf(&'static str),
}

#[cfg(test)]
mod tests;
