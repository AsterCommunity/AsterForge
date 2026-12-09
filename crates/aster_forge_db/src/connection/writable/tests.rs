//! The edge-triggered logging of the write probe: one WARN when the server starts refusing writes,
//! DEBUG while it keeps refusing, one INFO when it accepts writes again, nothing while it is
//! writable. The probe's effect on real pools is tested in `tests/read_only_failover.rs`.

use aster_forge_logging::Level;
use aster_forge_logging::test_support::CapturedLogs;

use super::WritableEdge;

fn levels(logs: &CapturedLogs) -> Vec<(Level, Option<String>)> {
    logs.events()
        .into_iter()
        .map(|event| (event.level, event.field("backend").map(str::to_owned)))
        .collect()
}

#[test]
fn the_first_refusal_warns_repeats_are_quiet_and_recovery_is_announced() {
    let logs = CapturedLogs::new();
    let edge = WritableEdge::default();
    let decisions = logs.capture(|| {
        [true, false, false, false, true, true, false, true]
            .map(|writable| edge.observe(writable, "postgres"))
    });
    assert_eq!(
        decisions,
        [true, false, false, false, true, true, false, true],
        "the decision is the probe's answer"
    );
    let postgres = Some("postgres".to_owned());
    assert_eq!(
        levels(&logs),
        [
            (Level::Warn, postgres.clone()),
            (Level::Debug, postgres.clone()),
            (Level::Debug, postgres.clone()),
            (Level::Info, postgres.clone()),
            (Level::Warn, postgres.clone()),
            (Level::Info, postgres),
        ]
    );
}

#[test]
fn a_writable_server_logs_nothing() {
    let logs = CapturedLogs::new();
    let edge = WritableEdge::default();
    logs.capture(|| {
        for _ in 0..3 {
            assert!(edge.observe(true, "mysql"));
        }
    });
    assert!(logs.events().is_empty(), "{}", logs.text());
}
