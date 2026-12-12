//! The retention cutoff (the batched delete runs in each domain's table tests, on every backend).

use std::time::Duration;

use chrono::{DateTime, TimeZone, Utc};

use super::cutoff;

/// The cutoff is the reading minus the retention; one reaching back to the Unix epoch or before,
/// one far before any time a backend stores, and one that overflows are all `None`, so the delete
/// sends no query.
#[test]
fn the_cutoff_stops_at_the_epoch() {
    let now = Utc.with_ymd_and_hms(2027, 1, 15, 8, 0, 0).unwrap();
    assert_eq!(
        cutoff(now, Duration::from_hours(24)),
        Some(Utc.with_ymd_and_hms(2027, 1, 14, 8, 0, 0).unwrap())
    );
    assert_eq!(cutoff(now, Duration::ZERO), Some(now));
    let since_epoch = now
        .signed_duration_since(DateTime::UNIX_EPOCH)
        .to_std()
        .expect("after the epoch");
    assert_eq!(cutoff(now, since_epoch), None, "at the epoch");
    assert_eq!(
        cutoff(now, since_epoch.saturating_sub(Duration::from_secs(1))),
        DateTime::UNIX_EPOCH.checked_add_signed(chrono::Duration::seconds(1)),
        "a second after the epoch"
    );
    assert_eq!(
        cutoff(now, Duration::from_hours(876_000_000)),
        None,
        "100,000 years"
    );
    assert_eq!(cutoff(now, Duration::MAX), None, "overflow");
}
