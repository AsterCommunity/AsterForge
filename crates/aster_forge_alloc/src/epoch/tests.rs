#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]
use aster_forge_logging::test_support::CapturedLogs;
use aster_forge_logging::{FailureEdge, Level};

use super::report;

fn failure() -> Result<(), std::io::Error> {
    Err(std::io::Error::other("mallctl failed"))
}

#[test]
fn repeated_failures_warn_once_and_recovery_is_info() {
    let failing = FailureEdge::new();
    let logs = CapturedLogs::new();
    logs.capture(|| {
        report(&failing, Ok::<_, std::io::Error>(()));
        for _ in 0..5 {
            report(&failing, failure());
        }
        report(&failing, Ok::<_, std::io::Error>(()));
        report(&failing, Ok::<_, std::io::Error>(()));
    });

    let levels: Vec<Level> = logs.events().iter().map(|event| event.level).collect();
    assert_eq!(
        levels,
        [
            Level::Warn,
            Level::Debug,
            Level::Debug,
            Level::Debug,
            Level::Debug,
            Level::Info
        ]
    );
    let events = logs.events();
    assert!(
        events[..5]
            .iter()
            .all(|event| event.field("error").is_some())
    );
    assert_eq!(events[5].message, "jemalloc stats epoch refresh recovered");
}

#[test]
fn a_new_outage_warns_again() {
    let failing = FailureEdge::new();
    let logs = CapturedLogs::new();
    logs.capture(|| {
        report(&failing, failure());
        report(&failing, Ok::<_, std::io::Error>(()));
        report(&failing, failure());
    });

    let levels: Vec<Level> = logs.events().iter().map(|event| event.level).collect();
    assert_eq!(levels, [Level::Warn, Level::Info, Level::Warn]);
}
