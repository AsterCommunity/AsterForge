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

/// A backlog of `left` rows a draining step's calls delete from: each call deletes up to its
/// limit, and counts its calls.
struct Backlog {
    left: u64,
    /// Rows another transaction holds at the head of every selection: a store selects them and
    /// skips them, so each call deletes that many fewer than its limit.
    held: u64,
    calls: u32,
}

impl Backlog {
    fn new(left: u64) -> Self {
        Self {
            left,
            held: 0,
            calls: 0,
        }
    }

    /// One call: up to `limit` rows, less the held ones its selection meets.
    fn delete(&mut self, limit: NonZeroU32) -> u64 {
        self.calls = self.calls.saturating_add(1);
        let reachable = u64::from(limit.get()).saturating_sub(self.held);
        let deleted = self.left.min(reachable);
        self.left = self.left.saturating_sub(deleted);
        deleted
    }
}

/// A backlog larger than one call is cleared in one run: the step calls again while a call
/// deletes anything, and stops at the first call that deletes nothing.
#[tokio::test(start_paused = true)]
async fn a_draining_step_clears_a_backlog_larger_than_one_call() {
    let batch = u64::from(UPKEEP_BATCH.get());
    for (backlog, calls) in [(2 * batch + 5, 4), (2 * batch, 3), (5, 2), (0, 1)] {
        let mut rows = Backlog::new(backlog);
        let mut steps = UpkeepSteps::default();
        steps
            .drain("audit log rows", "audit", |limit| {
                std::future::ready(Ok::<_, StepFailed>(rows.delete(limit)))
            })
            .await;
        assert_eq!(rows.left, 0, "{backlog}");
        assert_eq!(rows.calls, calls, "{backlog}");
        let expected = if backlog == 0 {
            ScheduledRunOutcome::Idle
        } else {
            ScheduledRunOutcome::Worked {
                summary: format!("deleted {backlog} audit log rows"),
            }
        };
        assert_eq!(steps.outcome(), expected, "{backlog}");
    }
}

/// A held row at the head of every selection ends each call one short of its limit (#824): the
/// step goes on, since a short call is no sign of being caught up, and clears everything the held
/// row does not hide; the held row waits for a later run.
#[tokio::test(start_paused = true)]
async fn a_held_head_does_not_end_the_step() {
    let batch = u64::from(UPKEEP_BATCH.get());
    let mut rows = Backlog::new(batch + 300);
    rows.held = 1;
    let mut steps = UpkeepSteps::default();
    steps
        .drain("audit log rows", "audit", |limit| {
            std::future::ready(Ok::<_, StepFailed>(rows.delete(limit)))
        })
        .await;
    assert_eq!(rows.left, 0, "every reachable row is deleted");
    assert_eq!(rows.calls, 3, "one short call, the rest, then an empty one");
    assert_eq!(
        steps.outcome(),
        ScheduledRunOutcome::Worked {
            summary: format!("deleted {} audit log rows", batch + 300)
        }
    );
}

/// The run's time budget ends a step that is still behind after the call that spends it, and the
/// summary says the next run goes on; a later step of the same run still makes its one call. The
/// budget runs on tokio's clock, which this test moves by hand: no sleep.
#[tokio::test(start_paused = true)]
async fn the_time_budget_ends_a_run_that_is_still_behind() {
    let batch = u64::from(UPKEEP_BATCH.get());
    let mut audit = Backlog::new(10 * batch);
    let mut mail = Backlog::new(3 * batch);
    let mut steps = UpkeepSteps::default();
    steps
        .drain("audit log rows", "audit", |limit| {
            let deleted = audit.delete(limit);
            async move {
                // Each call takes a third of the budget.
                tokio::time::advance(UPKEEP_RUN_BUDGET / 3).await;
                Ok::<_, StepFailed>(deleted)
            }
        })
        .await;
    assert_eq!(audit.calls, 3, "the third call spends the budget");
    assert_eq!(audit.left, 7 * batch, "the rest waits for the next run");
    steps
        .drain("mail outbox rows", "mail", |limit| {
            std::future::ready(Ok::<_, StepFailed>(mail.delete(limit)))
        })
        .await;
    assert_eq!(mail.calls, 1, "a step after the budget makes its one call");
    assert_eq!(
        steps.outcome(),
        ScheduledRunOutcome::Worked {
            summary: format!(
                "deleted {} audit log rows (the run's time budget is spent; the next run goes \
                 on), deleted {batch} mail outbox rows (the run's time budget is spent; the next \
                 run goes on)",
                3 * batch
            )
        }
    );

    // The next run has a budget of its own and catches up.
    let mut steps = UpkeepSteps::default();
    steps
        .drain("audit log rows", "audit", |limit| {
            std::future::ready(Ok::<_, StepFailed>(audit.delete(limit)))
        })
        .await;
    assert_eq!(audit.left, 0);
}

/// A call that fails ends its step: the run fails with the step's code, and the WARN carries the
/// rows the step's earlier calls deleted.
#[tokio::test(start_paused = true)]
async fn a_failing_call_ends_its_step_and_keeps_what_was_deleted() {
    let batch = u64::from(UPKEEP_BATCH.get());
    let mut calls = 0_u32;
    let mut steps = UpkeepSteps::default();
    let logs = CapturedLogs::new();
    logs.capture_future(steps.drain("audit log rows", "audit", |_limit| {
        calls = calls.saturating_add(1);
        std::future::ready(if calls == 1 {
            Ok(batch)
        } else {
            Err(StepFailed("audit"))
        })
    }))
    .await;
    assert_eq!(calls, 2);
    let warns: Vec<_> = logs
        .events()
        .into_iter()
        .filter(|event| event.level == Level::Warn)
        .collect();
    assert_eq!(warns.len(), 1, "{}", logs.text());
    assert_eq!(
        warns[0].field("deleted"),
        Some(batch.to_string().as_str()),
        "{}",
        logs.text()
    );
    assert_eq!(
        steps.outcome(),
        ScheduledRunOutcome::Failed {
            code: "audit",
            text: "the audit log rows step failed: the audit store did not answer".to_owned()
        }
    );
}
