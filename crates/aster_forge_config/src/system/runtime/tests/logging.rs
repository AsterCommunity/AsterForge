//! What the runtime caches log (#294): a replace logs its decision with key names at TRACE, never
//! a value. What a refused stored value logs is `DerivedConfig`'s (`derived/tests.rs`).

use aster_forge_logging::Level;
use aster_forge_logging::test_support::CapturedLogs;

use super::super::{CheckedCache, SyncRuntimeConfig};
use super::{hot_config, restart_config};

/// The periodic check compares every minute: a change held until restart is logged when it is
/// loaded, not at every comparison.
#[test]
fn comparing_with_stored_rows_logs_nothing() {
    let runtime_config = SyncRuntimeConfig::<()>::new();
    runtime_config.replace(vec![restart_config("port", "80"), hot_config("hot", "a")]);
    let logs = CapturedLogs::new();
    let changed = logs.capture(|| {
        runtime_config.changed_keys(vec![restart_config("port", "81"), hot_config("hot", "b")])
    });
    assert_eq!(changed, ["hot"]);
    assert_eq!(logs.events().len(), 0, "{}", logs.text());
}

/// A reload logs how many keys changed and how many wait for a restart at DEBUG, the key names
/// at TRACE, and never a value; nothing at INFO.
#[test]
fn a_reload_logs_its_decision_without_values() {
    let runtime_config = SyncRuntimeConfig::<()>::new();
    runtime_config.replace(vec![
        restart_config("restart_only", "first-value"),
        hot_config("hot", "first-value"),
    ]);
    let logs = CapturedLogs::new();
    logs.capture(|| {
        runtime_config.replace(vec![
            restart_config("restart_only", "second-value"),
            hot_config("hot", "second-value"),
        ])
    });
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
