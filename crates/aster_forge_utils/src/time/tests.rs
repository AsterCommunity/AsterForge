use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, NaiveDate, TimeDelta, Timelike, Utc};

use super::{
    Clock, LATEST_STORABLE, ManualClock, SystemClock, TimestampProblem, from_system_time, storable,
    stored_now,
};

fn at(rfc3339: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(rfc3339)
        .expect("valid time")
        .with_timezone(&Utc)
}

/// `2016-12-31T23:59:60.123456789Z`, the last leap second, which RFC 3339 parsing cannot build.
fn leap_second() -> DateTime<Utc> {
    NaiveDate::from_ymd_opt(2016, 12, 31)
        .and_then(|date| date.and_hms_nano_opt(23, 59, 59, 1_123_456_789))
        .expect("leap second")
        .and_utc()
}

/// Only properties that hold whatever the system clock does between two reads: the wall clock
/// may step either way, so nothing here orders a reading against another.
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "checks SystemClock against the raw system clock it wraps"
)]
fn system_clock_reads_whole_microseconds_near_the_system_time() {
    let reading = SystemClock.now();
    assert_eq!(reading.nanosecond() % 1_000, 0);
    assert!(reading.nanosecond() < 1_000_000_000);
    let system = DateTime::<Utc>::from(SystemTime::now());
    assert!((reading - system).abs() < TimeDelta::hours(1));
}

#[test]
fn system_times_before_the_epoch_and_outside_chrono_saturate_without_panicking() {
    let before_epoch = UNIX_EPOCH - Duration::from_millis(1_500);
    assert_eq!(from_system_time(before_epoch), at("1969-12-31T23:59:58.5Z"));
    if let Some(far_future) = UNIX_EPOCH.checked_add(Duration::from_secs(u64::MAX / 4)) {
        assert_eq!(from_system_time(far_future), DateTime::<Utc>::MAX_UTC);
    }
    if let Some(far_past) = UNIX_EPOCH.checked_sub(Duration::from_secs(u64::MAX / 4)) {
        assert_eq!(from_system_time(far_past), DateTime::<Utc>::MIN_UTC);
    }
}

#[test]
fn manual_clock_truncates_to_microseconds_and_holds_a_leap_second() {
    let clock = ManualClock::new(at("2026-01-02T03:04:05.123456789Z"));
    assert_eq!(clock.now(), at("2026-01-02T03:04:05.123456Z"));

    clock.set(leap_second());
    assert_eq!(clock.now(), at("2016-12-31T23:59:59.999999Z"));
    assert!(clock.now().nanosecond() < 1_000_000_000);
}

#[test]
fn manual_clock_steps_forwards_and_backwards_and_clones_share_the_time() {
    let clock = ManualClock::new(at("2026-01-01T00:00:00Z"));
    let shared: Arc<dyn Clock> = Arc::new(clock.clone());

    clock.advance(TimeDelta::seconds(90));
    assert_eq!(shared.now(), at("2026-01-01T00:01:30Z"));

    clock.advance(TimeDelta::seconds(-120));
    assert_eq!(shared.now(), at("2025-12-31T23:59:30Z"));

    clock.advance(TimeDelta::nanoseconds(1_999));
    assert_eq!(shared.now(), at("2025-12-31T23:59:30.000001Z"));

    clock.set(at("2000-01-01T00:00:00Z"));
    assert_eq!(shared.now(), at("2000-01-01T00:00:00Z"));
}

#[test]
fn manual_clock_saturates_at_the_ends_of_chronos_range() {
    let clock = ManualClock::new(DateTime::<Utc>::MAX_UTC);
    clock.advance(TimeDelta::days(1));
    assert_eq!(clock.now(), super::canonical(DateTime::<Utc>::MAX_UTC));

    clock.set(DateTime::<Utc>::MIN_UTC);
    clock.advance(TimeDelta::days(-1));
    assert_eq!(clock.now(), DateTime::<Utc>::MIN_UTC);
}

#[test]
fn storable_truncates_to_microseconds() {
    assert_eq!(
        storable(at("2026-01-02T03:04:05.123456789Z")),
        Ok(at("2026-01-02T03:04:05.123456Z"))
    );
}

#[test]
fn storable_refuses_a_leap_second() {
    assert_eq!(storable(leap_second()), Err(TimestampProblem::LeapSecond));
}

#[test]
fn storable_accepts_exactly_the_documented_datetime_range() {
    let first = at("1000-01-01T00:00:00Z");
    let last = at("9999-12-31T23:59:59.499999Z");
    assert_eq!(LATEST_STORABLE, last);
    assert_eq!(storable(first), Ok(first));
    assert_eq!(storable(last), Ok(last));
    // Sub-microsecond digits past the last microsecond truncate into range.
    assert_eq!(storable(at("9999-12-31T23:59:59.499999999Z")), Ok(last));
    assert_eq!(
        storable(first - TimeDelta::microseconds(1)),
        Err(TimestampProblem::BeforeYear1000)
    );
    assert_eq!(
        storable(last + TimeDelta::microseconds(1)),
        Err(TimestampProblem::AfterYear9999)
    );
    assert_eq!(
        storable(DateTime::<Utc>::MIN_UTC),
        Err(TimestampProblem::BeforeYear1000)
    );
    assert_eq!(
        storable(DateTime::<Utc>::MAX_UTC),
        Err(TimestampProblem::AfterYear9999)
    );
}

#[test]
fn every_clock_reading_in_range_is_storable_unchanged() {
    let clock = ManualClock::new(leap_second());
    assert_eq!(storable(clock.now()), Ok(clock.now()));
    assert_eq!(storable(SystemClock.now()).map(|_| ()), Ok(()));
}

#[test]
fn stored_now_is_a_storable_reading_from_the_epoch_on() {
    let clock = ManualClock::new(at("2026-01-02T03:04:05.123456789Z"));
    assert_eq!(stored_now(&clock), Ok(at("2026-01-02T03:04:05.123456Z")));

    clock.set(DateTime::UNIX_EPOCH);
    assert_eq!(stored_now(&clock), Ok(DateTime::UNIX_EPOCH));
    clock.advance(TimeDelta::microseconds(-1));
    assert_eq!(stored_now(&clock), Err(TimestampProblem::BeforeUnixEpoch));
    clock.set(at("0999-12-31T23:59:59Z"));
    assert_eq!(stored_now(&clock), Err(TimestampProblem::BeforeYear1000));

    clock.set(LATEST_STORABLE);
    assert_eq!(stored_now(&clock), Ok(LATEST_STORABLE));
    clock.advance(TimeDelta::microseconds(1));
    assert_eq!(stored_now(&clock), Err(TimestampProblem::AfterYear9999));
}

#[test]
fn stored_now_refuses_a_clock_that_returns_a_leap_second() {
    struct Broken;
    impl Clock for Broken {
        fn now(&self) -> DateTime<Utc> {
            leap_second()
        }
    }
    assert_eq!(stored_now(&Broken), Err(TimestampProblem::LeapSecond));
}
