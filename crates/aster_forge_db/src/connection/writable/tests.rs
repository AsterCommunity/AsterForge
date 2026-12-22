//! The write probe's decisions and logging at given instants: one connection replaced per
//! [`REPLACE_INTERVAL`] while the server refuses writes, one WARN per [`WARN_INTERVAL`] and the
//! INFO of a warned refusal only. The probe's effect on real pools is tested in
//! `tests/read_only_failover.rs`.

use std::time::{Duration, Instant};

use aster_forge_logging::Level;
use aster_forge_logging::test_support::CapturedLogs;

use super::{REPLACE_INTERVAL, ServerWrites, WARN_INTERVAL, WritableEdge};

/// The levels logged at `Info` and above, with their `backend` and `role` fields.
fn notable(logs: &CapturedLogs) -> Vec<(Level, Option<String>, Option<String>)> {
    logs.events()
        .into_iter()
        .filter(|event| matches!(event.level, Level::Warn | Level::Info))
        .map(|event| {
            (
                event.level,
                event.field("backend").map(str::to_owned),
                event.field("role").map(str::to_owned),
            )
        })
        .collect()
}

const JUST_UNDER: Duration = Duration::from_millis(1);

#[test]
fn a_refusing_server_loses_one_connection_per_interval() {
    let edge = WritableEdge::default();
    let start = Instant::now();
    let at = |offset: Duration| start + offset;
    assert!(
        edge.observe(
            ServerWrites::Accepted,
            "postgres",
            "writer",
            at(Duration::ZERO)
        ),
        "writable"
    );
    assert!(
        !edge.observe(
            ServerWrites::Refused,
            "postgres",
            "writer",
            at(Duration::ZERO)
        ),
        "the first refusal replaces at once"
    );
    for offset in [
        Duration::ZERO,
        Duration::from_millis(500),
        REPLACE_INTERVAL.saturating_sub(JUST_UNDER),
    ] {
        assert!(
            edge.observe(ServerWrites::Refused, "postgres", "writer", at(offset)),
            "kept {offset:?} after the last replacement"
        );
    }
    assert!(
        !edge.observe(
            ServerWrites::Refused,
            "postgres",
            "writer",
            at(REPLACE_INTERVAL)
        ),
        "replaced exactly one interval later"
    );
    assert!(edge.observe(
        ServerWrites::Refused,
        "postgres",
        "writer",
        at(REPLACE_INTERVAL)
    ));
    assert!(
        !edge.observe(
            ServerWrites::Refused,
            "postgres",
            "writer",
            at(REPLACE_INTERVAL * 3)
        ),
        "one replacement after a longer pause, not one per missed interval"
    );
    assert!(edge.observe(
        ServerWrites::Refused,
        "postgres",
        "writer",
        at(REPLACE_INTERVAL * 3 + JUST_UNDER)
    ));
}

#[test]
fn a_new_refusal_inside_the_interval_keeps_its_connection() {
    let edge = WritableEdge::default();
    let start = Instant::now();
    assert!(!edge.observe(ServerWrites::Refused, "mysql", "writer", start));
    assert!(edge.observe(
        ServerWrites::Accepted,
        "mysql",
        "writer",
        start + Duration::from_millis(100)
    ));
    assert!(
        edge.observe(
            ServerWrites::Refused,
            "mysql",
            "writer",
            start + Duration::from_millis(200)
        ),
        "the interval is the pool's, not the edge's"
    );
    assert!(!edge.observe(
        ServerWrites::Refused,
        "mysql",
        "writer",
        start + REPLACE_INTERVAL
    ));
}

#[test]
fn the_first_refusal_warns_and_its_recovery_is_announced() {
    let logs = CapturedLogs::new();
    let edge = WritableEdge::default();
    let start = Instant::now();
    logs.capture(|| {
        edge.observe(ServerWrites::Accepted, "postgres", "writer", start);
        for step in 0..5 {
            edge.observe(
                ServerWrites::Refused,
                "postgres",
                "writer",
                start + REPLACE_INTERVAL * step,
            );
        }
        edge.observe(
            ServerWrites::Accepted,
            "postgres",
            "writer",
            start + REPLACE_INTERVAL * 5,
        );
        edge.observe(
            ServerWrites::Accepted,
            "postgres",
            "writer",
            start + REPLACE_INTERVAL * 6,
        );
    });
    let postgres = Some("postgres".to_owned());
    let writer = Some("writer".to_owned());
    assert_eq!(
        notable(&logs),
        [
            (Level::Warn, postgres.clone(), writer.clone()),
            (Level::Info, postgres, writer),
        ],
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
        let mut writes = ServerWrites::Refused;
        while offset < WARN_INTERVAL {
            edge.observe(writes, "mysql", "writer", start + offset);
            writes = match writes {
                ServerWrites::Refused => ServerWrites::Accepted,
                ServerWrites::Accepted => ServerWrites::Refused,
            };
            offset += Duration::from_millis(250);
        }
        // The next refusal after the interval warns again; its recovery is announced.
        edge.observe(
            ServerWrites::Refused,
            "mysql",
            "writer",
            start + WARN_INTERVAL,
        );
        edge.observe(
            ServerWrites::Accepted,
            "mysql",
            "writer",
            start + WARN_INTERVAL + JUST_UNDER,
        );
    });
    let mysql = Some("mysql".to_owned());
    let writer = Some("writer".to_owned());
    assert_eq!(
        notable(&logs),
        [
            (Level::Warn, mysql.clone(), writer.clone()),
            (Level::Info, mysql.clone(), writer.clone()),
            (Level::Warn, mysql.clone(), writer.clone()),
            (Level::Info, mysql, writer),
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
            assert!(edge.observe(
                ServerWrites::Accepted,
                "mysql",
                "writer",
                start + REPLACE_INTERVAL * step
            ));
        }
    });
    assert!(logs.events().is_empty(), "{}", logs.text());
}

/// The probe's lines carry the pool `role` as well as the backend, so a process with a writer
/// pool and a dedicated pool (the audit writer's) can tell them apart.
#[test]
fn probe_logs_name_the_pool_role() {
    let logs = CapturedLogs::new();
    let edge = WritableEdge::default();
    let start = Instant::now();
    logs.capture(|| {
        edge.observe(ServerWrites::Refused, "postgres", "dedicated", start);
        edge.observe(
            ServerWrites::Accepted,
            "postgres",
            "dedicated",
            start + JUST_UNDER,
        );
    });
    let events = logs.events();
    assert_eq!(events.len(), 2, "{}", logs.text());
    for (event, level) in events.iter().zip([Level::Warn, Level::Info]) {
        assert_eq!(event.level, level, "{}", logs.text());
        assert_eq!(event.field("backend"), Some("postgres"));
        assert_eq!(event.field("role"), Some("dedicated"));
    }
}
