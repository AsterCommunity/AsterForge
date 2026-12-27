//! [`Clock`] and [`TxnClock`]: the one way Forge and products read the wall clock, and only
//! after their locks (#286, #404, #849, #852).
//!
//! A write that locks a row and then checks time (an expiry, a cooldown, a claim deadline, a
//! session) must read the clock **after** the lock is held ("D1"): a reading taken before it
//! misses the time spent waiting for the lock, so an insert would stamp a stale time and lose
//! part of its lifetime, and a consumption would compare a stale `now` against `expires_at` and
//! accept a row that expired while it waited.
//!
//! The rule is in the types, for Forge stores and products alike. A product wraps its
//! [`TimeSource`] once at startup ([`Clock::new`]), passes a clone to the call that makes its
//! [`ForgeReady`](crate::schema::ForgeReady) ([`verify`](crate::schema::verify),
//! [`SchemaPreflight::new`](crate::schema::SchemaPreflight::new) or
//! `run_product_migrations`; every store built from it gets that clock from
//! [`Verified::into_parts`](crate::schema::Verified::into_parts)) and shares one source with the
//! Forge APIs that take an `Arc<dyn TimeSource>` (`GcraLimiter::new`, `LoginBackoff::new`) by
//! calling [`Clock::time_source`] on its handle or on a clone (#988). The clock reads only:
//!
//! - [`TxnClock::now`], given a [`Held`] lock witness: a [`Locked`](crate::lock::Locked) row from
//!   a locking read or an ensure-and-lock ([`ensure_locked`](crate::lock::ensure_locked)), also
//!   one a store hands out mapped to its own type ([`Locked::map`](crate::lock::Locked::map));
//! - [`Inserted::stamp`](crate::lock::Inserted::stamp), for a row the transaction just inserted;
//! - [`Clock::now_unlocked`], for a reading no lock precedes, with the [`WaitBound`] that names
//!   what the statements after it may wait for.
//!
//! Reading the [`TimeSource`] directly is refused by the shared clippy contract
//! (`aster_forge_utils::time::TimeSource::now`), in products without exception. Only pure
//! functions take a `DateTime`. A trait a product implements is handed durations, never a
//! reading, and its implementation reads its own [`Clock`] after its locks.
//!
//! **A function that takes a lock and is handed a clock takes `&TxnClock`**, the narrower
//! handle: it has the two readings after a lock and not [`Clock::now_unlocked`], so a reading
//! there needs the lock's witness, and a helper that drops the witness
//! ([`Locked::into_row`](crate::lock::Locked::into_row)) before the reading no longer compiles.
//! State and stores hold a [`Clock`] and pass `&Clock`, which derefs to `&TxnClock`. A clock
//! parameter stays `&Clock` only where no witness can be passed (a reading before the lock, or a
//! lock taken by a raw statement, #622), with a comment saying why.
//!
//! **In a store, the reading after a lock is made where only `&TxnClock` is visible** (#852):
//! the store holds a [`Clock`], since most stores also read without a lock (a `SKIP LOCKED`
//! claim, a cleanup), so a method that takes a lock passes `&self.clock` to a function without
//! `self` that reads after it: an associated function of the store that does the locked work, a
//! helper that locks and returns the reading, or
//! [`Inserted::stamp`](crate::lock::Inserted::stamp). There `now_unlocked` does not exist. The
//! types don't reach the rest of the method's body, nor a closure that captures a [`Clock`]: an
//! unlocked reading added there still compiles, and the shared CI guard (aster-automation #48)
//! covers it.
//!
//! ```
//! use aster_forge_db::clock::{Clock, TxnClock, WaitBound};
//! use aster_forge_db::lock::{LockedOne, LockingSelect as _};
//! use aster_forge_db::transaction::InTransaction;
//!
//! struct Store {
//!     clock: Clock,
//! }
//!
//! impl Store {
//!     async fn touch_in<E: sea_orm::EntityTrait>(&self, txn: &impl InTransaction) {
//!         Self::touch_row::<E>(txn, &self.clock).await; // `&Clock` derefs to `&TxnClock`
//!     }
//!
//!     async fn touch_row<E: sea_orm::EntityTrait>(txn: &impl InTransaction, clock: &TxnClock) {
//!         if let Ok(LockedOne::Found(row)) = E::find().one_for_update(txn).await {
//!             let _ = clock.now(&row);
//!         }
//!     }
//!
//!     fn cleanup_cutoff(&self) {
//!         let _ = self.clock.now_unlocked(WaitBound::NoLock); // no lock precedes it
//!     }
//! }
//! ```
//!
//! A reading moved above its lock no longer compiles:
//!
//! ```compile_fail,E0061
//! use aster_forge_db::clock::TxnClock;
//! fn before_the_lock(clock: &TxnClock) {
//!     let _ = clock.now();
//! }
//! ```
//!
//! ```compile_fail,E0277
//! use aster_forge_db::clock::TxnClock;
//! fn without_a_witness(clock: &TxnClock, row: &u32) {
//!     let _ = clock.now(row);
//! }
//! ```
//!
//! a function that takes a lock, a store's locked work among them, has no unlocked reading:
//!
//! ```compile_fail,E0599
//! use aster_forge_db::clock::{TxnClock, WaitBound};
//! fn unlocked_reading(clock: &TxnClock) {
//!     let _ = clock.now_unlocked(WaitBound::NoLock);
//! }
//! ```
//!
//! there is no way back to the source inside it:
//!
//! ```compile_fail,E0616
//! use aster_forge_db::clock::TxnClock;
//! fn inner(clock: &TxnClock) {
//!     let _ = &clock.0;
//! }
//! ```
//!
//! and a function handed only the `&TxnClock` cannot reach the source either:
//! [`Clock::time_source`] is on the outer handle, not on `TxnClock`:
//!
//! ```compile_fail,E0599
//! use aster_forge_db::clock::TxnClock;
//! fn inner(clock: &TxnClock) {
//!     let _ = clock.time_source();
//! }
//! ```
//!
//! and a [`TxnClock`] is built only by [`Clock::new`]:
//!
//! ```compile_fail,E0423
//! use std::sync::Arc;
//! use aster_forge_db::clock::TxnClock;
//! use aster_forge_utils::time::TimeSource;
//! fn made_up(source: Arc<dyn TimeSource>) -> TxnClock {
//!     TxnClock(source)
//! }
//! ```

use std::ops::Deref;
use std::sync::Arc;

use aster_forge_utils::time::{TimeSource, TimestampProblem, storable};
use chrono::{DateTime, Utc};

use crate::lock::Held;

/// The clock as a function that takes a lock reads it: only after the lock, through
/// [`Self::now`] with the lock's witness, or [`Inserted::stamp`](crate::lock::Inserted::stamp)
/// (see the [module documentation](self)). Every reading is in stored form: microseconds,
/// within the range every backend stores, not before the Unix epoch.
///
/// The one inside a [`Clock`], reached as `&TxnClock` through its `Deref`. There is no
/// constructor, no `Deref` and no accessor for the source inside; [`Clock::time_source`] is on
/// the outer handle, which a function that takes a lock is not handed.
#[derive(Clone)]
pub struct TxnClock(Arc<dyn TimeSource>);

impl TxnClock {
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

    /// The one reading of the source, for [`Self::now`], [`Clock::now_unlocked`] and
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
            reason = "exemption 1 of #404: the one read of the time source behind TxnClock::now, Clock::now_unlocked and Inserted::stamp"
        )]
        let reading = self.0.now();
        let now = storable(reading)?;
        if now < DateTime::UNIX_EPOCH {
            return Err(TimestampProblem::BeforeUnixEpoch);
        }
        Ok(now)
    }
}

impl std::fmt::Debug for TxnClock {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("TxnClock(..)")
    }
}

/// The wall clock as Forge and products hold it: a [`TimeSource`], readable after a lock (through
/// its [`TxnClock`]) or with a named [`WaitBound`] (see the [module documentation](self)).
///
/// Cloning shares the source. It derefs to its [`TxnClock`], the handle a function that takes a
/// lock receives; [`Clock::time_source`] hands the shared source to the Forge APIs that take one,
/// and a `&TxnClock` cannot reach it.
#[derive(Clone)]
pub struct Clock(TxnClock);

impl Clock {
    /// The clock reading `source`: [`SystemClock`](aster_forge_utils::time::SystemClock) in
    /// production, `ManualClock` in tests. Build it once at startup and share clones of it (with
    /// the call that makes the `ForgeReady` and the product's own state), so the whole process
    /// reads one source.
    #[must_use]
    pub fn new(source: Arc<dyn TimeSource>) -> Self {
        Self(TxnClock(source))
    }

    /// The process's one time source, the `Arc` this clock wraps: for Forge types that take it in
    /// their constructor (`aster_forge_cache::GcraLimiter::new`, `LoginBackoff::new`), so they
    /// read the same source as this clock and the stores built from it (one `ManualClock` in
    /// tests) instead of a product holding a second `Arc` or building a `SystemClock` of its own
    /// (#443, #988).
    ///
    /// This is not a reading: read time through [`Clock`]'s methods, and never call
    /// [`TimeSource::now`] on the returned handle (the shared clippy contract refuses it outside
    /// Forge's documented exemptions). A function that takes a lock is handed `&TxnClock`, which
    /// has no accessor.
    #[must_use]
    pub fn time_source(&self) -> Arc<dyn TimeSource> {
        Arc::clone(&self.0.0)
    }

    /// The current time where no lock precedes the reading: a plain read, a cleanup, a fenced
    /// single statement, or a reading after a commit. `_bound` names, in code, what the
    /// statements after the reading may still wait for, so the reading can be that much older
    /// than the write it dates.
    ///
    /// # Errors
    ///
    /// As [`TxnClock::now`].
    pub fn now_unlocked(&self, _bound: WaitBound) -> Result<DateTime<Utc>, TimestampProblem> {
        self.0.read()
    }
}

impl Deref for Clock {
    type Target = TxnClock;

    /// The handle a function that takes a lock receives: a `&Clock` argument coerces to it.
    fn deref(&self) -> &TxnClock {
        &self.0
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
///
/// `#[non_exhaustive]` on purpose (#915): Forge's callers pass the bound and products only read
/// it in diagnostics, so a bound added later breaks nothing products branch on.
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
