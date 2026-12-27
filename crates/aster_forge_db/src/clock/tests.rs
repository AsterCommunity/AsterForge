use std::sync::Arc;

use aster_forge_utils::time::{LATEST_STORABLE, ManualClock, TimeSource, TimestampProblem};
use chrono::{DateTime, NaiveDate, TimeDelta, Utc};

use super::{Clock, WaitBound};

fn at(seconds: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(seconds, 0).expect("time")
}

/// Both readings are the shared stored form: the clock's value, refused before the epoch and
/// after the stored range.
#[test]
fn unlocked_readings_are_stored_readings() {
    let manual = ManualClock::new(at(1_800_000_000) + TimeDelta::microseconds(7));
    let clock = Clock::new(Arc::new(manual.clone()));
    for bound in [WaitBound::NoLock, WaitBound::RowLocksOf("a test")] {
        assert_eq!(
            clock.now_unlocked(bound),
            Ok(at(1_800_000_000) + TimeDelta::microseconds(7))
        );
    }
    manual.set(at(-1));
    assert_eq!(
        clock.now_unlocked(WaitBound::NoLock),
        Err(TimestampProblem::BeforeUnixEpoch)
    );
    manual.set(LATEST_STORABLE + TimeDelta::microseconds(1));
    assert_eq!(
        clock.now_unlocked(WaitBound::NoLock),
        Err(TimestampProblem::AfterYear9999)
    );
}

/// Clones share the clock, and `Debug` shows nothing of it.
#[test]
fn clones_share_the_clock() {
    let manual = ManualClock::new(at(0));
    let clock = Clock::new(Arc::new(manual.clone()));
    let clone = clock.clone();
    manual.advance(TimeDelta::seconds(5));
    assert_eq!(clone.read(), Ok(at(5)));
    assert_eq!(format!("{clock:?}"), "Clock(..)");
}

/// A reading is the stored form from the epoch on: sub-microsecond digits truncated, refused
/// before 1970 and beyond the stored range.
#[test]
fn a_reading_is_storable_from_the_epoch_on() {
    let manual = ManualClock::new(
        DateTime::parse_from_rfc3339("2026-01-02T03:04:05.123456789Z")
            .expect("time")
            .with_timezone(&Utc),
    );
    let clock = Clock::new(Arc::new(manual.clone()));
    assert_eq!(
        clock.read(),
        Ok(DateTime::parse_from_rfc3339("2026-01-02T03:04:05.123456Z")
            .expect("time")
            .with_timezone(&Utc))
    );

    manual.set(DateTime::UNIX_EPOCH);
    assert_eq!(clock.read(), Ok(DateTime::UNIX_EPOCH));
    manual.advance(TimeDelta::microseconds(-1));
    assert_eq!(clock.read(), Err(TimestampProblem::BeforeUnixEpoch));
    manual.set(
        DateTime::parse_from_rfc3339("0999-12-31T23:59:59Z")
            .expect("time")
            .with_timezone(&Utc),
    );
    assert_eq!(clock.read(), Err(TimestampProblem::BeforeYear1000));

    manual.set(LATEST_STORABLE);
    assert_eq!(clock.read(), Ok(LATEST_STORABLE));
    manual.advance(TimeDelta::microseconds(1));
    assert_eq!(clock.read(), Err(TimestampProblem::AfterYear9999));
}

/// `Clock::time_source` hands out the very source the clock and its clones wrap, so a Forge type
/// built from it reads the same clock in production and under a `ManualClock` (#988).
#[test]
fn time_source_is_the_shared_source() {
    let manual = ManualClock::new(at(1_800_000_000));
    let source: Arc<dyn TimeSource> = Arc::new(manual.clone());
    let clock = Clock::new(Arc::clone(&source));

    let shared = clock.time_source();
    assert!(Arc::ptr_eq(&source, &shared));
    assert!(Arc::ptr_eq(&shared, &clock.clone().time_source()));

    manual.advance(TimeDelta::seconds(7));
    assert_eq!(
        Clock::new(shared).read(),
        Ok(at(1_800_000_000) + TimeDelta::seconds(7))
    );
    assert_eq!(clock.read(), Ok(at(1_800_000_000) + TimeDelta::seconds(7)));
}

/// A source that breaks its contract and reads inside a leap second is refused, not stored.
#[test]
fn a_source_reading_a_leap_second_is_refused() {
    struct Broken;
    impl TimeSource for Broken {
        fn now(&self) -> DateTime<Utc> {
            NaiveDate::from_ymd_opt(2016, 12, 31)
                .and_then(|date| date.and_hms_nano_opt(23, 59, 59, 1_123_456_789))
                .expect("leap second")
                .and_utc()
        }
    }
    assert_eq!(
        Clock::new(Arc::new(Broken)).read(),
        Err(TimestampProblem::LeapSecond)
    );
}
