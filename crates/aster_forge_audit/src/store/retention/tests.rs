//! The retention cutoff.

#![expect(
    clippy::unwrap_used,
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]
use chrono::{TimeZone, Utc};

use super::retention_cutoff;

/// The retention cutoff is the reading minus the retention; one reaching back to the Unix epoch
/// or before (or past `chrono`'s range) is `None`, so the delete touches nothing.
#[test]
fn the_retention_cutoff_stops_at_the_epoch() {
    let now = Utc.with_ymd_and_hms(2027, 1, 15, 8, 0, 0).unwrap();
    assert_eq!(
        retention_cutoff(now, std::time::Duration::from_hours(24)),
        Some(Utc.with_ymd_and_hms(2027, 1, 14, 8, 0, 0).unwrap())
    );
    assert_eq!(retention_cutoff(now, std::time::Duration::ZERO), Some(now));
    let since_epoch = (now - chrono::DateTime::UNIX_EPOCH)
        .to_std()
        .expect("after the epoch");
    assert_eq!(retention_cutoff(now, since_epoch), None);
    assert_eq!(retention_cutoff(now, std::time::Duration::MAX), None);
}
