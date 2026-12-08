//! [`ManualClock`]: a clock the test sets and moves, forwards or backwards.

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use chrono::{DateTime, TimeDelta, Utc};

use super::{TimeSource, canonical};

/// A [`TimeSource`] the test moves by hand. Clones share the time, so a test keeps one clone and
/// hands another (as `Arc<dyn TimeSource>`, inside `aster_forge_db::clock::Clock::new`) to the code
/// under test, and reads expected times through that same handle.
///
/// It keeps the [`TimeSource`] guarantees: every value it is given is truncated to microseconds and a
/// time inside a leap second is held at `23:59:59.999999`. [`Self::advance`] takes a negative
/// delta, so a test can step the clock **backwards** the way an NTP step or a VM migration does.
/// Values beyond chrono's range saturate to [`DateTime::<Utc>::MIN_UTC`] or
/// [`DateTime::<Utc>::MAX_UTC`].
#[derive(Debug, Clone)]
pub struct ManualClock(Arc<AtomicI64>);

impl ManualClock {
    /// A clock reading `at`.
    #[must_use]
    pub fn new(at: DateTime<Utc>) -> Self {
        Self(Arc::new(AtomicI64::new(micros(at))))
    }

    /// Sets the time to `at`, earlier or later than the current one.
    pub fn set(&self, at: DateTime<Utc>) {
        self.0.store(micros(at), Ordering::SeqCst);
    }

    /// Moves the time by `by`; a negative `by` steps it backwards.
    pub fn advance(&self, by: TimeDelta) {
        let mut current = self.0.load(Ordering::SeqCst);
        loop {
            let next = micros(from_micros(current).checked_add_signed(by).unwrap_or(
                if by < TimeDelta::zero() {
                    DateTime::<Utc>::MIN_UTC
                } else {
                    DateTime::<Utc>::MAX_UTC
                },
            ));
            match self
                .0
                .compare_exchange(current, next, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return,
                Err(actual) => current = actual,
            }
        }
    }
}

impl TimeSource for ManualClock {
    fn now(&self) -> DateTime<Utc> {
        from_micros(self.0.load(Ordering::SeqCst))
    }
}

/// `at` normalized as a reading, in microseconds since the Unix epoch. chrono's whole range fits
/// in an `i64` of microseconds (±2^63 µs is about ±292 000 years).
fn micros(at: DateTime<Utc>) -> i64 {
    canonical(at).timestamp_micros()
}

/// The time `micros` stands for; every value [`micros`] returns converts back.
fn from_micros(micros: i64) -> DateTime<Utc> {
    DateTime::from_timestamp_micros(micros).unwrap_or(if micros < 0 {
        DateTime::<Utc>::MIN_UTC
    } else {
        DateTime::<Utc>::MAX_UTC
    })
}
