use std::time::Duration;

use tokio::time::Instant;

use super::{MAX_POLL_DELAY, poll_deadline};

/// A poll interval past what the clock can add (a product's configuration) schedules the timer
/// poll at the cap instead of panicking on the overflow (#688).
#[test]
fn a_poll_delay_past_the_clock_is_capped() {
    let now = Instant::now();
    assert_eq!(poll_deadline(now, Duration::MAX), now + MAX_POLL_DELAY);
    assert_eq!(
        poll_deadline(now, Duration::from_secs(5)),
        now + Duration::from_secs(5)
    );
}
