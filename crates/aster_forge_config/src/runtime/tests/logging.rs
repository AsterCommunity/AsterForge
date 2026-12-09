//! What the runtime caches log (#294): a replace logs its decision with key names at TRACE, never
//! a value. What a refused stored value logs is `DerivedConfig`'s (`derived/tests.rs`).

use aster_forge_logging::Level;
use aster_forge_logging::test_support::CapturedLogs;

use super::super::{AsyncRuntimeConfig, SyncRuntimeConfig};
use super::{StaticStore, config};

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
