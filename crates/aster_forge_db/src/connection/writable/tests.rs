//! The write probe's decisions and logging at given instants: one connection replaced per
//! [`REPLACE_INTERVAL`] while the server refuses writes, one WARN per [`WARN_INTERVAL`] and the
//! INFO of a warned refusal only. The probe's effect on real pools is tested in
//! `tests/read_only_failover.rs`.

use std::time::{Duration, Instant};

use aster_forge_logging::Level;
use aster_forge_logging::test_support::CapturedLogs;

use super::{REPLACE_INTERVAL, WARN_INTERVAL, WritableEdge};

/// The levels logged at `Info` and above, with their `backend` field.
fn notable(logs: &CapturedLogs) -> Vec<(Level, Option<String>)> {
    logs.events()
        .into_iter()
        .filter(|event| matches!(event.level, Level::Warn | Level::Info))
        .map(|event| (event.level, event.field("backend").map(str::to_owned)))
        .collect()
}

const JUST_UNDER: Duration = Duration::from_millis(1);

#[test]
fn a_refusing_server_loses_one_connection_per_interval() {
    let edge = WritableEdge::default();
    let start = Instant::now();
    let at = |offset: Duration| start + offset;
    assert!(
        edge.observe(true, "postgres", at(Duration::ZERO)),
        "writable"
    );
    assert!(
        !edge.observe(false, "postgres", at(Duration::ZERO)),
        "the first refusal replaces at once"
    );
    for offset in [
        Duration::ZERO,
        Duration::from_millis(500),
        REPLACE_INTERVAL.saturating_sub(JUST_UNDER),
    ] {
        assert!(
            edge.observe(false, "postgres", at(offset)),
            "kept {offset:?} after the last replacement"
        );
    }
    assert!(
        !edge.observe(false, "postgres", at(REPLACE_INTERVAL)),
        "replaced exactly one interval later"
    );
    assert!(edge.observe(false, "postgres", at(REPLACE_INTERVAL)));
    assert!(
        !edge.observe(false, "postgres", at(REPLACE_INTERVAL * 3)),
        "one replacement after a longer pause, not one per missed interval"
    );
    assert!(edge.observe(false, "postgres", at(REPLACE_INTERVAL * 3 + JUST_UNDER)));
}

#[test]
fn a_new_refusal_inside_the_interval_keeps_its_connection() {
    let edge = WritableEdge::default();
    let start = Instant::now();
    assert!(!edge.observe(false, "mysql", start));
    assert!(edge.observe(true, "mysql", start + Duration::from_millis(100)));
    assert!(
        edge.observe(false, "mysql", start + Duration::from_millis(200)),
        "the interval is the pool's, not the edge's"
    );
    assert!(!edge.observe(false, "mysql", start + REPLACE_INTERVAL));
}

#[test]
fn the_first_refusal_warns_and_its_recovery_is_announced() {
    let logs = CapturedLogs::new();
    let edge = WritableEdge::default();
    let start = Instant::now();
    logs.capture(|| {
        edge.observe(true, "postgres", start);
        for step in 0..5 {
            edge.observe(false, "postgres", start + REPLACE_INTERVAL * step);
        }
        edge.observe(true, "postgres", start + REPLACE_INTERVAL * 5);
        edge.observe(true, "postgres", start + REPLACE_INTERVAL * 6);
    });
    let postgres = Some("postgres".to_owned());
    assert_eq!(
        notable(&logs),
        [(Level::Warn, postgres.clone()), (Level::Info, postgres)],
        "{}",
        logs.text()
    );
}

#[test]
fn mixed_servers_warn_once_per_warn_interval() {
    let logs = CapturedLogs::new();
    let edge = WritableEdge::default();
    let start = Instant::now();
    logs.capture(|| {
        // Every probe flips, for a minute less a millisecond.
        let mut offset = Duration::ZERO;
        let mut writable = false;
        while offset < WARN_INTERVAL {
            edge.observe(writable, "mysql", start + offset);
            writable = !writable;
            offset += Duration::from_millis(250);
        }
        // The next refusal after the interval warns again; its recovery is announced.
        edge.observe(false, "mysql", start + WARN_INTERVAL);
        edge.observe(true, "mysql", start + WARN_INTERVAL + JUST_UNDER);
    });
    let mysql = Some("mysql".to_owned());
    assert_eq!(
        notable(&logs),
        [
            (Level::Warn, mysql.clone()),
            (Level::Info, mysql.clone()),
            (Level::Warn, mysql.clone()),
            (Level::Info, mysql),
        ],
        "{}",
        logs.text()
    );
}

#[test]
fn a_writable_server_logs_nothing() {
    let logs = CapturedLogs::new();
    let edge = WritableEdge::default();
    let start = Instant::now();
    logs.capture(|| {
        for step in 0..3 {
            assert!(edge.observe(true, "mysql", start + REPLACE_INTERVAL * step));
        }
    });
    assert!(logs.events().is_empty(), "{}", logs.text());
}
