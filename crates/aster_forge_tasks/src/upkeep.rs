//! What Forge domains share to ship their upkeep as one scheduled task each (#706): the settings
//! a product declares for them ([`UpkeepInterval`], [`RetentionDays`]), read on every run from the
//! product's live configuration ([`UpkeepSettings`]), and the outcome of a run of several cleanup
//! steps ([`UpkeepSteps`]).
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

use crate::{ScheduledRunOutcome, ScheduledTask, ScheduledTaskName};

/// How many rows one step of an upkeep run deletes at most; a backlog larger than that is caught
/// up over the following runs.
pub const UPKEEP_BATCH: NonZeroU32 = match NonZeroU32::new(10_000) {
    Some(batch) => batch,
    None => NonZeroU32::MIN,
};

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
/// run. Cheap to clone.
pub struct UpkeepSettings<R: 'static> {
    config: Arc<SyncRuntimeConfig<R>>,
    interval: &'static ConfigKey<UpkeepInterval, R>,
}

impl<R: 'static> Clone for UpkeepSettings<R> {
    fn clone(&self) -> Self {
        Self {
            config: Arc::clone(&self.config),
            interval: self.interval,
        }
    }
}

impl<R: Send + Sync + 'static> UpkeepSettings<R> {
    /// The settings read from `config`, the product's configuration cache, with `interval` as
    /// every upkeep task's interval.
    #[must_use]
    pub const fn new(
        config: Arc<SyncRuntimeConfig<R>>,
        interval: &'static ConfigKey<UpkeepInterval, R>,
    ) -> Self {
        Self { config, interval }
    }

    /// A domain's upkeep task: `name` and `display_name` in the catalog, the interval key read
    /// after every run (a stored value that does not read is the key's default, with one WARN per
    /// failure run), and `run`, the run's body. For the domain crates' `upkeep` methods.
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
        let unreadable = FailureEdge::new();
        ScheduledTask {
            name,
            display_name,
            interval: move || {
                let interval = match settings.interval.read(&*settings.config) {
                    Ok(interval) => {
                        if unreadable.recovered() == Recovery::RunEnded {
                            aster_forge_logging::info!(
                                key = settings.interval.key(),
                                "the upkeep interval reads again"
                            );
                        }
                        interval
                    }
                    Err(error) => {
                        if unreadable.failed() == FailureRun::Started {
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

/// The outcome of one upkeep run of several steps. Every step runs, whatever the earlier ones
/// did: the run is [`ScheduledRunOutcome::Failed`] with the first failing step's code when one
/// failed, [`ScheduledRunOutcome::Worked`] with what each step deleted when any deleted a row,
/// and [`ScheduledRunOutcome::Idle`] otherwise.
#[derive(Debug, Default)]
pub struct UpkeepSteps {
    deleted: Vec<(&'static str, u64)>,
    failure: Option<(&'static str, String)>,
}

impl UpkeepSteps {
    /// A run with no step yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Records a step: `what` it deletes ("expired sessions"), the stable `code` of its failure
    /// and its `result`, how many rows it deleted. A failure is logged at WARN.
    pub fn record<E: std::error::Error + 'static>(
        &mut self,
        what: &'static str,
        code: &'static str,
        result: Result<u64, E>,
    ) {
        match result {
            Ok(0) => {}
            Ok(deleted) => self.deleted.push((what, deleted)),
            Err(error) => {
                aster_forge_logging::warn!(
                    step = what,
                    error = &error as &dyn std::error::Error,
                    "an upkeep step failed; the run goes on"
                );
                if self.failure.is_none() {
                    self.failure = Some((code, format!("deleting {what} failed: {error}")));
                }
            }
        }
    }

    /// Records the failure of a step that deletes nothing (`doing`: "rechecking the quarantined
    /// tasks"), logged at WARN like a deleting step's.
    #[cfg(feature = "store")]
    pub(crate) fn failed(
        &mut self,
        doing: &'static str,
        code: &'static str,
        error: &(dyn std::error::Error + 'static),
    ) {
        aster_forge_logging::warn!(
            step = doing,
            error = error,
            "an upkeep step failed; the run goes on"
        );
        if self.failure.is_none() {
            self.failure = Some((code, format!("{doing} failed: {error}")));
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
            .map(|(what, deleted)| format!("deleted {deleted} {what}"))
            .collect::<Vec<_>>()
            .join(", ");
        ScheduledRunOutcome::Worked { summary }
    }
}

#[cfg(test)]
mod tests;
