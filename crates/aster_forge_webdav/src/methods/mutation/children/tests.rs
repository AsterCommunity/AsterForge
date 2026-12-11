#![expect(
    clippy::unchecked_time_subtraction,
    reason = "test code: a panic fails the test"
)]

use std::time::{Duration, Instant};

use super::WarnWindow;

#[test]
fn a_warning_silences_the_next_ones_for_one_period_then_re_arms() {
    let window = WarnWindow::new();
    let start = Instant::now();
    assert!(window.due(start));
    assert!(!window.due(start));
    assert!(!window.due(start + WarnWindow::PERIOD - Duration::from_nanos(1)));
    assert!(window.due(start + WarnWindow::PERIOD));
    assert!(!window.due(start + WarnWindow::PERIOD + Duration::from_secs(1)));
    assert!(window.due(start + WarnWindow::PERIOD * 2));
}

#[test]
fn a_reading_before_the_last_warning_stays_silent() {
    let window = WarnWindow::new();
    let start = Instant::now();
    assert!(window.due(start + Duration::from_secs(10)));
    assert!(!window.due(start));
}
