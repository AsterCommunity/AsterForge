//! What Forge domains share to ship their upkeep as one scheduled task each (#706): the settings
//! a product declares for them ([`UpkeepInterval`], [`RetentionDays`]), read on every run from the
//! product's live configuration ([`UpkeepSettings`]), and a run of several cleanup steps
//! ([`UpkeepSteps`]), each catching up within the run's time budget (#820).
//!
//! A domain builds its task (`AuditLogStore::upkeep`, `MailOutboxStore::upkeep`,
//! `AccountFlows::upkeep`, ...); the product registers it in its leased group like one of its own:
//!
//! ```ignore
//! let upkeep = UpkeepSettings::new(config.clone(), &UPKEEP_INTERVAL);
//! group.register(audit.upkeep(&upkeep, &AUDIT_LOG_RETENTION_DAYS));
//! group.register(outbox.upkeep(&upkeep, &MAIL_OUTBOX_RETENTION_DAYS));
//! ```

use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;

use aster_forge_config::system::{ConfigKey, SyncRuntimeConfig};
use aster_forge_logging::{FailureEdge, FailureRun, Recovery};
use aster_forge_utils::setting::{Bounded, Bounds, CountBounds, DurationBounds};
use futures::future::BoxFuture;
use tokio::time::Instant;

use crate::{ScheduledRunOutcome, ScheduledTask, ScheduledTaskName};

/// How many rows one call of a draining step ([`UpkeepSteps::drain`]) deletes at most. Public for
/// tests only (feature `test-support`), which build a backlog larger than one call.
pub const UPKEEP_BATCH: NonZeroU32 = match NonZeroU32::new(10_000) {
    Some(batch) => batch,
    None => NonZeroU32::MIN,
};

/// How long the draining steps of one upkeep run go on calling while they are behind: the
/// shortest upkeep interval ([`UpkeepIntervalBounds`]). The budget is checked between calls, so
/// a run takes at most the budget, plus the call that overshoots it, plus one call of each step
/// after it (every step makes its first call). A step still behind when it is spent stops, and
/// the next run goes on from what is left. A run that long keeps its firing: the scheduled task's
/// claim (two minutes by default) is renewed every third of its TTL while the body runs, and the
/// group's runtime lease by its own supervisor; a shutdown or a lost lease stops the body at its
/// next await.
pub(crate) const UPKEEP_RUN_BUDGET: Duration = Duration::from_secs(UpkeepIntervalBounds::MIN);

/// The jitter cap of every upkeep task: runs of several instances' groups spread a little.
const UPKEEP_JITTER_CAP: Duration = Duration::from_secs(30);

/// The interval of a domain's upkeep: 1 minute to 1 day, in seconds.
#[derive(Debug)]
pub enum UpkeepIntervalBounds {}

impl Bounds for UpkeepIntervalBounds {
    const MIN: u64 = 60;
    const MAX: u64 = 24 * 60 * 60;
    const NAME: &'static str = "upkeep interval (seconds)";
}

impl DurationBounds for UpkeepIntervalBounds {}

/// A value of [`UpkeepIntervalBounds`]: the setting a product declares for its domains' upkeep
/// (one key may serve every domain). A constant out of range does not compile:
///
/// ```compile_fail,E0080
/// const TOO_SHORT: aster_forge_tasks::UpkeepInterval = aster_forge_tasks::UpkeepInterval::secs::<59>();
/// ```
pub type UpkeepInterval = Bounded<UpkeepIntervalBounds>;

/// How long finished rows are kept: 0 to 36,500 days, where 0 keeps them forever.
#[derive(Debug)]
pub enum RetentionDaysBounds {}

impl Bounds for RetentionDaysBounds {
    const MIN: u64 = 0;
    const MAX: u64 = 36_500;
    const NAME: &'static str = "retention (days, 0 keeps forever)";
}

impl CountBounds for RetentionDaysBounds {}

/// A value of [`RetentionDaysBounds`]: the setting a product declares for each retention a domain
/// keeps (audit logs, mail outbox rows, finished tasks). A negative value does not parse, so the
/// product's write check refuses it. A constant out of range does not compile:
///
/// ```compile_fail,E0080
/// const TOO_LONG: aster_forge_tasks::RetentionDays = aster_forge_tasks::RetentionDays::new::<36501>();
/// ```
pub type RetentionDays = Bounded<RetentionDaysBounds>;

/// What one run of an upkeep keeps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Retention {
    /// Nothing is deleted: the setting is 0, or the stored value does not read.
    Forever,
    /// Rows older than this are deleted.
    For(Duration),
}

impl From<RetentionDays> for Retention {
    fn from(days: RetentionDays) -> Self {
        match days.get::<u64>() {
            0 => Self::Forever,
            days => Self::For(Duration::from_secs(days.saturating_mul(24 * 60 * 60))),
        }
    }
}

/// The product's live configuration and the interval key its domains' upkeep tasks read on every
/// run. Cheap to clone; build it once and pass it to every domain, so the tasks share one WARN
/// for a bad interval.
pub struct UpkeepSettings<R: 'static> {
    config: Arc<SyncRuntimeConfig<R>>,
    interval: &'static ConfigKey<UpkeepInterval, R>,
    /// The interval key's failure edge, shared by every task (the one key several tasks read).
    interval_unreadable: Arc<FailureEdge>,
}

impl<R: 'static> Clone for UpkeepSettings<R> {
    fn clone(&self) -> Self {
        Self {
            config: Arc::clone(&self.config),
            interval: self.interval,
            interval_unreadable: Arc::clone(&self.interval_unreadable),
        }
    }
}

impl<R: Send + Sync + 'static> UpkeepSettings<R> {
    /// The settings read from `config`, the product's configuration cache, with `interval` as
    /// every upkeep task's interval.
    #[must_use]
    pub fn new(
        config: Arc<SyncRuntimeConfig<R>>,
        interval: &'static ConfigKey<UpkeepInterval, R>,
    ) -> Self {
        Self {
            config,
            interval,
            interval_unreadable: Arc::new(FailureEdge::new()),
        }
    }

    /// A domain's upkeep task: `name` and `display_name` in the catalog, the interval key read
    /// after every run (a stored value that does not read is the key's default, with one WARN per
    /// failure run across every task these settings built), and `run`, the run's body. For the domain crates' `upkeep` methods.
    ///
    /// The body is a boxed future, a language limit rather than a lint workaround: a closure
    /// returned from a domain's `upkeep` method cannot name its `async` block's type (`impl Trait`
    /// in an `Fn` bound's return type is not stable), so the future is erased. It costs one
    /// allocation per run, at an upkeep's cadence (an hour by default).
    #[must_use]
    pub fn task<Run>(
        &self,
        name: ScheduledTaskName,
        display_name: &'static str,
        run: Run,
    ) -> ScheduledTask<
        impl Fn() -> Duration + Send + Sync + 'static,
        impl Fn() -> BoxFuture<'static, ScheduledRunOutcome> + Send + Sync + 'static,
    >
    where
        Run: Fn() -> BoxFuture<'static, ScheduledRunOutcome> + Send + Sync + 'static,
    {
        let settings = self.clone();
        ScheduledTask {
            name,
            display_name,
            interval: move || {
                let interval = match settings.interval.read(&*settings.config) {
                    Ok(interval) => {
                        if settings.interval_unreadable.recovered() == Recovery::RunEnded {
                            aster_forge_logging::info!(
                                key = settings.interval.key(),
                                "the upkeep interval reads again"
                            );
                        }
                        interval
                    }
                    Err(error) => {
                        if settings.interval_unreadable.failed() == FailureRun::Started {
                            aster_forge_logging::warn!(
                                key = settings.interval.key(),
                                error = &error as &dyn std::error::Error,
                                "the upkeep interval does not read; using its default"
                            );
                        }
                        settings.interval.default_value()
                    }
                };
                Duration::from_secs(interval.as_secs())
            },
            jitter_cap: Some(UPKEEP_JITTER_CAP),
            run,
        }
    }

    /// The retention stored under `key`, read on every call: [`Retention::Forever`] for 0, and
    /// for a stored value that does not read (a negative or out-of-range value written outside
    /// the product's check, or text): when in doubt nothing is deleted. Such a value is logged at
    /// WARN once per failure run.
    #[must_use]
    pub fn retention(&self, key: &'static ConfigKey<RetentionDays, R>) -> RetentionSetting<R> {
        RetentionSetting {
            config: Arc::clone(&self.config),
            key,
            unreadable: FailureEdge::new(),
        }
    }
}

/// One retention key of an upkeep task ([`UpkeepSettings::retention`]).
pub struct RetentionSetting<R: 'static> {
    config: Arc<SyncRuntimeConfig<R>>,
    key: &'static ConfigKey<RetentionDays, R>,
    unreadable: FailureEdge,
}

impl<R: Send + Sync + 'static> RetentionSetting<R> {
    /// The retention now (see [`UpkeepSettings::retention`]).
    #[must_use]
    pub fn read(&self) -> Retention {
        match self.key.read(&*self.config) {
            Ok(days) => {
                if self.unreadable.recovered() == Recovery::RunEnded {
                    aster_forge_logging::info!(
                        key = self.key.key(),
                        "the retention setting reads again"
                    );
                }
                days.into()
            }
            Err(error) => {
                if self.unreadable.failed() == FailureRun::Started {
                    aster_forge_logging::warn!(
                        key = self.key.key(),
                        error = &error as &dyn std::error::Error,
                        "the retention setting does not read; keeping every row until it does"
                    );
                }
                Retention::Forever
            }
        }
    }
}

/// One upkeep run of several steps (start one with `UpkeepSteps::default()`), and its outcome.
/// Every step runs, whatever the earlier ones did: the run is [`ScheduledRunOutcome::Failed`]
/// with the first failing step's code when one failed, [`ScheduledRunOutcome::Worked`] with what
/// each step deleted when any deleted a row, and [`ScheduledRunOutcome::Idle`] otherwise.
#[derive(Debug, Default)]
pub struct UpkeepSteps {
    deleted: Vec<Deleted>,
    failure: Option<(&'static str, String)>,
    /// When the run's first draining step began: the run's time budget runs from it.
    started: Option<Instant>,
}

/// What one step deleted.
#[derive(Debug)]
struct Deleted {
    what: &'static str,
    rows: u64,
    left: Left,
}

/// Whether a step left expired rows for the next run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Left {
    /// The step's last call deleted nothing: it caught up, or every row it could still reach is
    /// held by another transaction (those wait for the next run).
    None,
    /// The run's time budget was spent while the step was still behind.
    ForTheNextRun,
}

impl UpkeepSteps {
    /// Runs a step that deletes in calls of at most 10,000 rows (`call` gets the limit and returns
    /// how many of the rows that limit bounds it deleted), and records it as [`Self::record`]
    /// does.
    ///
    /// The step calls again while a call deletes anything, and stops at a call that deletes
    /// nothing or once the run's draining steps have taken the run's time budget (60 seconds, the
    /// shortest upkeep interval). A call that comes back short of its limit is no sign of being
    /// caught up (#824): most stores select the oldest rows without a lock, then skip those
    /// another transaction holds, so a held row at the head of the selection ends a call short
    /// while rows past it are left, and the next call deletes them. Only a call that deletes nothing has nothing more to
    /// do; it costs one more selection a step once caught up. The first call always runs, so every
    /// step makes progress in every run; the budget is checked between calls. A failing call ends
    /// the step: the run fails with its `code`, and the WARN carries the rows the step deleted
    /// before it.
    pub async fn drain<E, F, Fut>(&mut self, what: &'static str, code: &'static str, mut call: F)
    where
        E: std::error::Error + 'static,
        F: FnMut(NonZeroU32) -> Fut,
        Fut: Future<Output = Result<u64, E>>,
    {
        let started = *self.started.get_or_insert_with(Instant::now);
        let mut rows = 0_u64;
        let left = loop {
            let deleted = match call(UPKEEP_BATCH).await {
                Ok(deleted) => deleted,
                Err(error) => return self.fail(what, code, &error, rows),
            };
            if deleted == 0 {
                break Left::None;
            }
            rows = rows.saturating_add(deleted);
            if started.elapsed() >= UPKEEP_RUN_BUDGET {
                break Left::ForTheNextRun;
            }
        };
        if rows > 0 {
            self.deleted.push(Deleted { what, rows, left });
        }
    }

    /// Records a step: `what` it works on ("expired sessions"), the stable `code` of its failure
    /// and its `result`, how many rows it deleted (0 for a step that deletes nothing, such as the
    /// quarantine recheck). A failure is logged at WARN, and its text is "the {what} step failed:
    /// {error}".
    pub fn record<E: std::error::Error + 'static>(
        &mut self,
        what: &'static str,
        code: &'static str,
        result: Result<u64, E>,
    ) {
        match result {
            Ok(0) => {}
            Ok(rows) => self.deleted.push(Deleted {
                what,
                rows,
                left: Left::None,
            }),
            Err(error) => self.fail(what, code, &error, 0),
        }
    }

    /// Logs a failed step at WARN, with the rows it `deleted` before it failed, and keeps the
    /// first failure.
    fn fail<E: std::error::Error + 'static>(
        &mut self,
        what: &'static str,
        code: &'static str,
        error: &E,
        deleted: u64,
    ) {
        aster_forge_logging::warn!(
            step = what,
            deleted,
            error = error as &dyn std::error::Error,
            "an upkeep step failed; the run goes on"
        );
        if self.failure.is_none() {
            self.failure = Some((code, format!("the {what} step failed: {error}")));
        }
    }

    /// The run's outcome.
    #[must_use]
    pub fn outcome(self) -> ScheduledRunOutcome {
        if let Some((code, text)) = self.failure {
            return ScheduledRunOutcome::Failed { code, text };
        }
        if self.deleted.is_empty() {
            return ScheduledRunOutcome::Idle;
        }
        let summary = self
            .deleted
            .iter()
            .map(|deleted| match deleted.left {
                Left::None => format!("deleted {} {}", deleted.rows, deleted.what),
                Left::ForTheNextRun => format!(
                    "deleted {} {} (the run's time budget is spent; the next run goes on)",
                    deleted.rows, deleted.what
                ),
            })
            .collect::<Vec<_>>()
            .join(", ");
        ScheduledRunOutcome::Worked { summary }
    }
}

#[cfg(test)]
mod tests;
