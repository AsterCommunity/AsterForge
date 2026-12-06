use std::sync::Arc;

use aster_forge_utils::time::{LATEST_STORABLE, ManualClock, TimestampProblem};
use chrono::{DateTime, TimeDelta, Utc};

use super::{StoreClock, WaitBound};

fn at(seconds: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(seconds, 0).expect("time")
}

/// Both readings are the shared stored form: the clock's value, refused before the epoch and
/// after the stored range.
#[test]
fn unlocked_readings_are_stored_readings() {
    let manual = ManualClock::new(at(1_800_000_000) + TimeDelta::microseconds(7));
    let clock = StoreClock::new(Arc::new(manual.clone()));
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
    let clock = StoreClock::new(Arc::new(manual.clone()));
    let clone = clock.clone();
    manual.advance(TimeDelta::seconds(5));
    assert_eq!(clone.read(), Ok(at(5)));
    assert_eq!(format!("{clock:?}"), "StoreClock(..)");
}
