//! The upkeep settings read on every run, and the outcome of a run of several steps.

#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use std::sync::Arc;
use std::time::Duration;

use aster_forge_config::system::{
    ConfigSource, ConfigValueType, ConfigVisibility, SyncRuntimeConfig, SystemConfigEntry,
};
use aster_forge_logging::Level;
use aster_forge_logging::test_support::CapturedLogs;

use super::*;

aster_forge_config::define_config_registry! {
    static REGISTRY: ConfigRegistry<Product> = [Upkeep];
}

aster_forge_config::define_config_group! {
    group Upkeep: ConfigGroup<Product>;
    const INTERVAL: UpkeepInterval = ("upkeep_interval_secs", UpkeepInterval::secs::<3600>);
    const RETENTION: RetentionDays = ("retention_days", RetentionDays::new::<90>);
}

const DAY: Duration = Duration::from_hours(24);

fn entry(key: &str, value: &str) -> SystemConfigEntry {
    SystemConfigEntry {
        id: 1,
        key: key.to_owned(),
        value: value.to_owned(),
        value_type: ConfigValueType::Number,
        requires_restart: false,
        is_sensitive: false,
        source: ConfigSource::System,
        visibility: ConfigVisibility::Private,
        category: "maintenance".to_owned(),
        description: "test config".to_owned(),
        namespace: String::new(),
        updated_at: chrono::DateTime::UNIX_EPOCH,
        updated_by: None,
    }
}

fn config() -> Arc<SyncRuntimeConfig<Product>> {
    SyncRuntimeConfig::<Product>::load_at_startup(Vec::new()).into_config()
}

#[test]
fn retention_days_of_zero_keep_forever() {
    assert_eq!(
        Retention::from(RetentionDays::new::<0>()),
        Retention::Forever
    );
    assert_eq!(
        Retention::from(RetentionDays::new::<90>()),
        Retention::For(Duration::from_hours(90 * 24))
    );
    assert_eq!(
        Retention::from(RetentionDays::new::<36_500>()),
        Retention::For(Duration::from_hours(36_500 * 24))
    );
    assert!(
        "-1".parse::<RetentionDays>().is_err(),
        "a negative is refused"
    );
    assert!("36501".parse::<RetentionDays>().is_err());
}

/// The retention is read on every call: the default when nothing is stored, the stored value
/// once it changes, and forever for 0. A stored value that does not read (a negative or other
/// text written outside the product's check) keeps every row, with one WARN while it lasts and
/// one INFO once it reads again; it never falls back to the default, which could delete rows.
#[test]
fn the_retention_is_read_every_run_and_unreadable_keeps_forever() {
    let config = config();
    let settings = UpkeepSettings::new(Arc::clone(&config), &INTERVAL);
    let retention = settings.retention(&RETENTION);
    let logs = CapturedLogs::new();
    let reads = logs.capture(|| {
        let mut reads = vec![retention.read()];
        for stored in ["0", "7", "-1", "forever", "36501", "30"] {
            config.apply(entry("retention_days", stored));
            reads.push(retention.read());
        }
        reads
    });
    assert_eq!(
        reads,
        [
            Retention::For(Duration::from_hours(90 * 24)),
            Retention::Forever,
            Retention::For(Duration::from_hours(7 * 24)),
            Retention::Forever,
            Retention::Forever,
            Retention::Forever,
            Retention::For(Duration::from_hours(30 * 24)),
        ]
    );
    let events = logs.events();
    let warned = events
        .iter()
        .filter(|event| event.level == Level::Warn)
        .collect::<Vec<_>>();
    assert_eq!(warned.len(), 1, "{}", logs.text());
    assert_eq!(warned[0].field("key"), Some("retention_days"));
    assert_eq!(
        events
            .iter()
            .filter(|event| event.message == "the retention setting reads again")
            .count(),
        1,
        "{}",
        logs.text()
    );
}

/// The task's interval is read after every run; a stored value that does not read is the key's
/// default (an interval deletes nothing), with one WARN.
#[test]
fn the_interval_is_read_every_run_and_unreadable_is_the_default() {
    let config = config();
    let settings = UpkeepSettings::new(Arc::clone(&config), &INTERVAL);
    let task = settings.task(
        ScheduledTaskName::new("com.astercosm.forge.test.upkeep"),
        "Test upkeep",
        || futures::FutureExt::boxed(async { ScheduledRunOutcome::Idle }),
    );
    assert_eq!(task.name.as_str(), "com.astercosm.forge.test.upkeep");
    assert_eq!(task.display_name, "Test upkeep");
    assert_eq!(task.jitter_cap, Some(Duration::from_secs(30)));
    let logs = CapturedLogs::new();
    let intervals = logs.capture(|| {
        let mut intervals = vec![(task.interval)()];
        for stored in ["120", "59", "-5", "86400"] {
            config.apply(entry("upkeep_interval_secs", stored));
            intervals.push((task.interval)());
        }
        intervals
    });
    assert_eq!(
        intervals,
        [
            Duration::from_hours(1),
            Duration::from_mins(2),
            Duration::from_hours(1),
            Duration::from_hours(1),
            DAY,
        ]
    );
    assert_eq!(
        logs.events()
            .iter()
            .filter(|event| event.level == Level::Warn)
            .count(),
        1,
        "{}",
        logs.text()
    );
}

/// Two domains' tasks built from one settings (a clone each, as products pass them) read one bad
/// interval: one WARN, not one per task, and one INFO once it reads again.
#[test]
fn a_bad_interval_warns_once_for_every_task() {
    let config = config();
    let settings = UpkeepSettings::new(Arc::clone(&config), &INTERVAL);
    let idle = || futures::FutureExt::boxed(async { ScheduledRunOutcome::Idle });
    let audit = settings.clone().task(
        ScheduledTaskName::new("com.astercosm.forge.test.audit"),
        "Audit upkeep",
        idle,
    );
    let mail = settings.clone().task(
        ScheduledTaskName::new("com.astercosm.forge.test.mail"),
        "Mail upkeep",
        idle,
    );
    let logs = CapturedLogs::new();
    logs.capture(|| {
        config.apply(entry("upkeep_interval_secs", "-5"));
        for _ in 0..2 {
            assert_eq!((audit.interval)(), Duration::from_hours(1));
            assert_eq!((mail.interval)(), Duration::from_hours(1));
        }
        config.apply(entry("upkeep_interval_secs", "120"));
        assert_eq!((audit.interval)(), Duration::from_mins(2));
        assert_eq!((mail.interval)(), Duration::from_mins(2));
    });
    let count = |level| {
        logs.events()
            .iter()
            .filter(|event| event.level == level)
            .count()
    };
    assert_eq!(count(Level::Warn), 1, "{}", logs.text());
    assert_eq!(count(Level::Info), 1, "{}", logs.text());
}

/// The probe error of a failing step.
#[derive(Debug, thiserror::Error)]
#[error("the {0} store did not answer")]
struct StepFailed(&'static str);

/// Every step runs: the outcome is idle when nothing was deleted, the deletions when some were,
/// and the first failure's code when one failed, whatever the steps after it did.
#[test]
fn a_run_of_steps_reports_its_first_failure_or_what_it_deleted() {
    let idle = {
        let mut steps = UpkeepSteps::default();
        steps.record("sessions", "sessions", Ok::<_, StepFailed>(0));
        steps.outcome()
    };
    assert_eq!(idle, ScheduledRunOutcome::Idle);

    let worked = {
        let mut steps = UpkeepSteps::default();
        steps.record("expired sessions", "sessions", Ok::<_, StepFailed>(12));
        steps.record("links", "links", Ok::<_, StepFailed>(0));
        steps.record("cooldowns", "cooldowns", Ok::<_, StepFailed>(3));
        steps.outcome()
    };
    assert_eq!(
        worked,
        ScheduledRunOutcome::Worked {
            summary: "deleted 12 expired sessions, deleted 3 cooldowns".to_owned()
        }
    );

    let logs = CapturedLogs::new();
    let failed = logs.capture(|| {
        let mut steps = UpkeepSteps::default();
        steps.record("sessions", "sessions", Ok::<_, StepFailed>(5));
        steps.record("links", "links", Err(StepFailed("link")));
        steps.record("cooldowns", "cooldowns", Err(StepFailed("cooldown")));
        steps.outcome()
    });
    assert_eq!(
        failed,
        ScheduledRunOutcome::Failed {
            code: "links",
            text: "the links step failed: the link store did not answer".to_owned()
        }
    );
    assert_eq!(
        logs.events()
            .iter()
            .filter(|event| event.level == Level::Warn)
            .count(),
        2,
        "each failing step is logged: {}",
        logs.text()
    );
}
