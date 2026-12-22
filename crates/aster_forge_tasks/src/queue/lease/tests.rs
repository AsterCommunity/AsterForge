use std::time::Duration;

use chrono::Utc;

use super::LeaseTtl;

/// The one-second lease is the boundary: its renewal timeout equals the lease itself, so the
/// worker's give-up point coincides with expiry instead of preceding it. Longer leases keep the
/// timeout strictly below the lease.
#[test]
fn the_shortest_lease_has_a_renewal_timeout_equal_to_the_lease() {
    let one_second = LeaseTtl::secs::<1>();
    for heartbeat in [
        Duration::from_millis(1),
        Duration::from_millis(500),
        Duration::from_secs(1),
    ] {
        assert_eq!(
            one_second.renewal_timeout(heartbeat),
            Duration::from_secs(1),
            "one-second lease, {heartbeat:?} heartbeat"
        );
    }
    assert!(
        LeaseTtl::secs::<2>().renewal_timeout(Duration::from_millis(500)) < Duration::from_secs(2),
        "a two-second lease gives up strictly before expiry"
    );
}

#[test]
fn lease_timing_matches_yggdrasil_and_drive_policy() {
    let now = chrono::DateTime::<Utc>::from_timestamp(1_800_000_000, 0).expect("a valid time");
    let minute = LeaseTtl::secs::<60>();

    assert_eq!(minute.expires_at(now), now + chrono::Duration::seconds(60));
    assert_eq!(
        minute.stale_before(now),
        now - chrono::Duration::seconds(60)
    );
    assert_eq!(
        minute.renewal_timeout(Duration::from_secs(10)),
        Duration::from_secs(50)
    );
    let second = LeaseTtl::secs::<1>();
    assert_eq!(
        second.renewal_timeout(Duration::from_secs(10)),
        Duration::from_secs(1)
    );
}

/// The compile-time constructor builds the same lease as the run-time one, at both ends of
/// the range (#435); one second past a day is refused at run time.
#[test]
fn a_constant_lease_equals_the_run_time_one() {
    const MINUTE: LeaseTtl = LeaseTtl::secs::<60>();
    assert_eq!(MINUTE.as_duration(), Duration::from_mins(1));
    let secs = |secs: u32| LeaseTtl::from_secs(std::num::NonZeroU32::new(secs).expect("not zero"));
    assert_eq!(Ok(LeaseTtl::secs::<1>()), secs(1));
    assert_eq!(Ok(LeaseTtl::secs::<86_400>()), secs(86_400));
    assert_eq!(secs(86_401), Err(super::LeaseTooLong { max_secs: 86_400 }));
    assert_eq!(
        LeaseTtl::from_secs(std::num::NonZeroU32::MAX),
        Err(super::LeaseTooLong { max_secs: 86_400 })
    );
}

#[test]
fn lease_times_saturate_inside_the_stored_range() {
    let longest = LeaseTtl::secs::<86_400>();
    assert_eq!(
        longest.expires_at(aster_forge_utils::time::LATEST_STORABLE),
        aster_forge_utils::time::LATEST_STORABLE
    );
    assert_eq!(
        longest.stale_before(chrono::DateTime::<Utc>::MIN_UTC),
        chrono::DateTime::<Utc>::MIN_UTC
    );
}
