//! What the runtime caches and readers log (#294): an invalid value warns once per key per load,
//! and a replace logs its decision with key names at TRACE, never a value.

use aster_forge_logging::Level;
use aster_forge_logging::test_support::CapturedLogs;

use super::super::{
    AsyncRuntimeConfig, SyncRuntimeConfig, read_bool, read_bounded_u64, read_positive_u64,
};
use super::{StaticStore, config};

const SECRET_VALUE: &str = "not-a-number-but-a-secret";

fn levels(logs: &CapturedLogs, message: &str) -> Vec<Level> {
    logs.events()
        .iter()
        .filter(|event| event.message == message)
        .map(|event| event.level)
        .collect()
}

const INVALID: &str = "invalid runtime config; using default";

/// One invalid key gives one WARN per reload, however often it is read: the repeats are DEBUG,
/// and the next reload warns again.
#[test]
fn one_invalid_key_warns_once_per_reload_not_per_read() {
    let runtime_config = SyncRuntimeConfig::new();
    let logs = CapturedLogs::new();
    logs.capture(|| {
        for _reload in 0..2 {
            runtime_config.replace(vec![
                config("ttl", SECRET_VALUE, false),
                config("enabled", "true", false),
            ]);
            for _read in 0..3 {
                let snapshot = runtime_config.snapshot();
                assert_eq!(read_positive_u64(&snapshot, "ttl", 30), 30);
                assert!(read_bool(&snapshot, "enabled", false));
            }
        }
    });
    assert_eq!(
        levels(&logs, INVALID),
        [
            Level::Warn,
            Level::Debug,
            Level::Debug,
            Level::Warn,
            Level::Debug,
            Level::Debug
        ],
        "{}",
        logs.text()
    );
    let events = logs.events();
    let warning = events
        .iter()
        .find(|event| event.level == Level::Warn)
        .expect("a warning");
    assert_eq!(warning.field("key"), Some("ttl"));
    assert_eq!(warning.field("reason"), Some("not_positive_integer"));
    assert!(!logs.text().contains(SECRET_VALUE), "{}", logs.text());
}

/// Each key warns on its own, and a changed value of a key warns again within one load.
#[test]
fn every_key_and_every_applied_value_warns_once() {
    let runtime_config = SyncRuntimeConfig::new();
    runtime_config.replace(vec![config("a", "x", false), config("b", "y", false)]);
    let logs = CapturedLogs::new();
    logs.capture(|| {
        let snapshot = runtime_config.snapshot();
        read_positive_u64(&snapshot, "a", 1);
        read_bounded_u64(&snapshot, "b", 1, 1, 10);
        read_positive_u64(&snapshot, "a", 1);
        // An apply changes `a`: its next refusal warns again; `b` keeps its record.
        runtime_config.apply(config("a", "still-bad", false));
        let snapshot = runtime_config.snapshot();
        read_positive_u64(&snapshot, "a", 1);
        read_bounded_u64(&snapshot, "b", 1, 1, 10);
    });
    let warned: Vec<_> = logs
        .events()
        .iter()
        .filter(|event| event.message == INVALID && event.level == Level::Warn)
        .map(|event| event.field("key").unwrap_or_default().to_owned())
        .collect();
    assert_eq!(warned, ["a", "b", "a"], "{}", logs.text());
    let bounded = logs
        .events()
        .into_iter()
        .find(|event| event.field("key") == Some("b"))
        .expect("b");
    assert_eq!(bounded.field("min"), Some("1"));
    assert_eq!(bounded.field("max"), Some("10"));
}

/// A lookup that tracks no loads (a map) warns on every refusal, as before.
#[test]
fn a_plain_map_warns_on_every_refusal() {
    let map = std::collections::HashMap::from([("ttl".to_owned(), "0".to_owned())]);
    let logs = CapturedLogs::new();
    logs.capture(|| {
        read_positive_u64(&map, "ttl", 5);
        read_positive_u64(&map, "ttl", 5);
    });
    assert_eq!(levels(&logs, INVALID), [Level::Warn, Level::Warn]);
}

/// The periodic check compares every minute: a change held until restart is logged when it is
/// loaded, not at every comparison.
#[test]
fn comparing_with_stored_rows_logs_nothing() {
    let runtime_config = SyncRuntimeConfig::new();
    runtime_config.replace(vec![config("port", "80", true), config("hot", "a", false)]);
    let logs = CapturedLogs::new();
    let changed = logs.capture(|| {
        runtime_config.changed_keys(vec![config("port", "81", true), config("hot", "b", false)])
    });
    assert_eq!(changed, ["hot"]);
    assert_eq!(logs.events().len(), 0, "{}", logs.text());
}

/// A reload logs how many keys changed and how many wait for a restart at DEBUG, the key names
/// at TRACE, and never a value; nothing at INFO.
#[tokio::test]
async fn a_reload_logs_its_decision_without_values() {
    let runtime_config = AsyncRuntimeConfig::new();
    runtime_config
        .reload(&StaticStore(vec![
            config("restart_only", "first-value", true),
            config("hot", "first-value", false),
        ]))
        .await
        .unwrap();
    let logs = CapturedLogs::new();
    logs.capture_future(async {
        runtime_config
            .reload(&StaticStore(vec![
                config("restart_only", "second-value", true),
                config("hot", "second-value", false),
            ]))
            .await
            .unwrap();
    })
    .await;
    let events = logs.events();
    let replaced = events
        .iter()
        .find(|event| event.message == "runtime config replaced")
        .expect("the decision");
    assert_eq!(replaced.level, Level::Debug);
    assert_eq!(replaced.field("changed"), Some("1"));
    assert_eq!(replaced.field("restart_required"), Some("1"));
    let keys: Vec<_> = events
        .iter()
        .filter(|event| event.level == Level::Trace)
        .filter_map(|event| event.field("key"))
        .collect();
    assert_eq!(keys, ["restart_only", "hot"], "{}", logs.text());
    let text = logs.text();
    assert!(!text.contains("value"), "{text}");
    assert!(
        events.iter().all(|event| event.level >= Level::Debug),
        "{text}"
    );
}
