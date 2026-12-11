#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]
use super::StartupNotes;
use crate::Level;
use crate::test_support::CapturedLogs;

#[test]
fn notes_keep_their_order_and_level() {
    let mut notes = StartupNotes::without_config_file();
    notes.info("created config.toml");
    notes.warn("config.toml is readable by other users");
    notes.info(String::from("generated auth.mfa_secret_key"));
    assert_eq!(
        notes.take(),
        [
            (Level::Info, "created config.toml".to_owned()),
            (
                Level::Warn,
                "config.toml is readable by other users".to_owned()
            ),
            (Level::Info, "generated auth.mfa_secret_key".to_owned()),
        ]
    );
    // Taken once: nothing is left to emit or to print.
    assert_eq!(notes.take().len(), 0);
}

/// Emitted once each, at its level, in order; the collector is empty afterwards, so dropping it
/// prints nothing.
#[test]
fn emitted_notes_are_events_at_their_level() {
    let mut notes = StartupNotes::without_config_file();
    notes.info("first");
    notes.warn("second");
    let logs = CapturedLogs::new();
    logs.capture(|| notes.emit());
    let events = logs.events();
    assert_eq!(events.len(), 2, "{}", logs.text());
    assert_eq!(events[0].level, Level::Info);
    assert_eq!(events[0].field("note"), Some("first"));
    assert_eq!(events[1].level, Level::Warn);
    assert_eq!(events[1].field("note"), Some("second"));
    assert_eq!(events[1].message, "noted before logging started");
}
