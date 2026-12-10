//! The one wall-clock source of Forge, and the one check of a timestamp a store writes (#219).
//!
//! A [`TimeSource`] is what a product **implements** or picks ([`SystemClock`] in production,
//! `ManualClock` in tests, feature `test-support`); it is never read directly outside Forge's
//! documented exemptions. Everything reads time through `aster_forge_db::clock::Clock`, the handle
//! that wraps a [`TimeSource`]: `now(&held)` after a lock, `now_unlocked(WaitBound)` where no lock
//! precedes the reading (#404). The shared clippy contract refuses `TimeSource::now`, as it refuses
//! `chrono::Utc::now` and `std::time::SystemTime::now`.
//!
//! The wall clock is for timestamps that are recorded and compared with recorded ones. It may
//! step backwards (an NTP step, a VM migration, a manual correction, an unsmeared leap second),
//! so anything that measures elapsed time, a timeout, an interval or a backoff uses a monotonic
//! clock (`std::time::Instant` or `tokio::time`) instead, and every difference of a stored
//! timestamp and a reading may be negative: saturate or clamp it, never feed it to something that
//! panics or wraps on a negative value.
//!
//! [`storable`] checks a timestamp that did not come from a reading (one a product supplied, or
//! one derived from a reading) before a store writes it: one validator for every store.

use chrono::{DateTime, NaiveDate, NaiveDateTime, NaiveTime, Timelike, Utc};

#[cfg(any(test, feature = "test-support"))]
mod manual;
#[cfg(any(test, feature = "test-support"))]
pub use manual::ManualClock;

/// Nanoseconds in one second: chrono's sub-second nanoseconds reach this inside a leap second
/// (`23:59:60`).
const NANOS_PER_SECOND: u32 = 1_000_000_000;

/// Nanoseconds in one microsecond, the canonical precision.
const NANOS_PER_MICRO: u32 = 1_000;

/// The last microsecond of a second, in nanoseconds: where a reading inside a leap second is held.
const LAST_MICROSECOND_NANOS: u32 = NANOS_PER_SECOND - NANOS_PER_MICRO;

/// A wall-clock time source: implemented, never read outside Forge's exemptions (see the
/// [module documentation](self)).
///
/// # Guarantees
///
/// Every reading of [`SystemClock`] and `ManualClock`, and of any implementation a product
/// writes (this is the contract it must keep):
///
/// - is **truncated to whole microseconds**, the precision every backend stores (`datetime(6)` on
///   `MySQL`, `timestamptz` on `PostgreSQL`; `SQLite` would keep nanoseconds), so a value read
///   back equals the value written;
/// - **never falls inside a leap second** (chrono's `23:59:60`, which `SQLite` stores as is,
///   `PostgreSQL` rolls into the next second and `MySQL` rejects). A reading inside one is held at
///   `23:59:59.999999`: time keeps moving forward and stays in the same second's bucket.
///
/// A reading is **not** monotonic: the wall clock can step backwards. Use it for timestamps that
/// are recorded, never to measure elapsed time.
///
/// Readers read the source after taking their locks, so the reading follows any wait. `now` must
/// return promptly and must not wait on the operation it serves.
pub trait TimeSource: Send + Sync {
    /// The current time, truncated to microseconds and outside any leap second.
    fn now(&self) -> DateTime<Utc>;
}

/// The system wall clock: what production passes.
///
/// A system time outside chrono's range (before the year −262143 or after 262142) saturates to
/// [`DateTime::<Utc>::MIN_UTC`] or [`DateTime::<Utc>::MAX_UTC`]; a time before the Unix epoch is
/// returned as such. Reading never panics, unlike `Utc::now()` on a clock before 1970.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl TimeSource for SystemClock {
    #[expect(
        clippy::disallowed_methods,
        reason = "the one production read of the system clock, which every other read goes through"
    )]
    fn now(&self) -> DateTime<Utc> {
        canonical(from_system_time(std::time::SystemTime::now()))
    }
}

/// `time` as a UTC timestamp, saturated to chrono's range.
fn from_system_time(time: std::time::SystemTime) -> DateTime<Utc> {
    match time.duration_since(std::time::UNIX_EPOCH) {
        Ok(after) => chrono::TimeDelta::from_std(after)
            .ok()
            .and_then(|after| DateTime::UNIX_EPOCH.checked_add_signed(after))
            .unwrap_or(DateTime::<Utc>::MAX_UTC),
        Err(before) => chrono::TimeDelta::from_std(before.duration())
            .ok()
            .and_then(|before| DateTime::UNIX_EPOCH.checked_sub_signed(before))
            .unwrap_or(DateTime::<Utc>::MIN_UTC),
    }
}

/// `at` as a [`TimeSource`] returns it: truncated to microseconds, and a time inside a leap second held
/// at the last microsecond before it (`23:59:59.999999`). Held back, not rolled forward, so a
/// reading never runs ahead of the time it stands for.
pub(crate) fn canonical(at: DateTime<Utc>) -> DateTime<Utc> {
    let nanos = at.nanosecond();
    let nanos = if nanos >= NANOS_PER_SECOND {
        LAST_MICROSECOND_NANOS
    } else {
        // The remainder is at most `nanos`, so this never saturates.
        nanos.saturating_sub(nanos % NANOS_PER_MICRO)
    };
    // Both values are below a billion, which `with_nanosecond` always accepts; a leap second can
    // only fall on a `:59` second, so the held value is `:59.999999`.
    at.with_nanosecond(nanos).unwrap_or(at)
}

/// Why [`storable`] refused a timestamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TimestampProblem {
    /// The time falls inside a leap second (chrono's `23:59:60`), which the backends store
    /// differently or not at all.
    #[error("must not fall inside a leap second")]
    LeapSecond,
    /// The time is before `1000-01-01T00:00:00Z`, the earliest `MySQL` `datetime(6)` stores.
    #[error("must not be before the year 1000")]
    BeforeYear1000,
    /// The time is after `9999-12-31T23:59:59.499999Z` ([`LATEST_STORABLE`]), the end of
    /// `MySQL`'s documented `DATETIME` range.
    #[error("must not be after 9999-12-31T23:59:59.499999Z")]
    AfterYear9999,
    /// A clock reading is before the Unix epoch (readings through `aster_forge_db::clock::Clock`
    /// only).
    #[error("must not be before the Unix epoch")]
    BeforeUnixEpoch,
}

/// The earliest storable time, `1000-01-01T00:00:00Z`.
const STORABLE_MIN: NaiveDateTime = match NaiveDate::from_ymd_opt(1000, 1, 1) {
    Some(date) => NaiveDateTime::new(date, NaiveTime::MIN),
    None => NaiveDateTime::MIN,
};

/// The latest storable time, `9999-12-31T23:59:59.499999Z`.
const STORABLE_MAX: NaiveDateTime = match (
    NaiveDate::from_ymd_opt(9999, 12, 31),
    NaiveTime::from_hms_micro_opt(23, 59, 59, 499_999),
) {
    (Some(date), Some(time)) => NaiveDateTime::new(date, time),
    _ => NaiveDateTime::MAX,
};

/// The latest time [`storable`] accepts, `9999-12-31T23:59:59.499999Z`: the end of `MySQL`'s
/// documented `DATETIME` range (<https://dev.mysql.com/doc/refman/8.4/en/datetime.html>), the
/// strictest documented bound of the three backends. `MySQL` 8.4 does read back `.999999`, but
/// nothing documents it. A store that caps a derived time (a deadline far in the future) caps it
/// here.
pub const LATEST_STORABLE: DateTime<Utc> = STORABLE_MAX.and_utc();

/// `at` exactly as every backend stores it, or why no backend can.
///
/// The one check of a timestamp a store writes that did not come straight from a [`TimeSource`]: a
/// product-supplied time (a scheduled send, an enablement time) and a time derived from a reading
/// (`now + ttl`). Stores wrap the problem in their own error (`InvalidEntry { field, problem }`
/// for a request field) and write the returned value.
///
/// - Sub-microsecond digits are truncated, the same way on every backend.
/// - A time inside a leap second is refused ([`TimestampProblem::LeapSecond`]): it is not Forge's
///   own reading, so the store cannot tell which neighbouring second the caller meant.
/// - The range is `1000-01-01T00:00:00Z` to [`LATEST_STORABLE`] (`9999-12-31T23:59:59.499999Z`),
///   `MySQL`'s documented `DATETIME` range, which also sorts correctly as `SQLite` text.
///
/// # Errors
///
/// The [`TimestampProblem`] of `at`: the leap second first, then the range.
pub fn storable(at: DateTime<Utc>) -> Result<DateTime<Utc>, TimestampProblem> {
    if at.nanosecond() >= NANOS_PER_SECOND {
        return Err(TimestampProblem::LeapSecond);
    }
    let at = canonical(at);
    if at.naive_utc() < STORABLE_MIN {
        return Err(TimestampProblem::BeforeYear1000);
    }
    if at.naive_utc() > STORABLE_MAX {
        return Err(TimestampProblem::AfterYear9999);
    }
    Ok(at)
}

#[cfg(test)]
mod tests;
