//! A scheduled task's run status (#695): what its last run did, whether it is failing and since
//! when, kept on its catalog row. [`ScheduledRunState::next`] is the only transition function;
//! a completion applies it with the claim's fence, and writes the events it returns (one when a
//! failure run starts, one when it ends, one per run that did work), never one row per run.

use std::num::NonZeroU32;

use chrono::{DateTime, Utc};

/// What one run of a scheduled task did: its body's result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScheduledRunOutcome {
    /// Nothing to do, or healthy: no event, unless it ends a failure run.
    Idle,
    /// It did work: `summary` is bounded operator text ("removed 12 expired sessions"), cut to
    /// its column.
    Worked {
        /// What it did.
        summary: String,
    },
    /// It ran but found the system degraded (a health check whose components partly answer):
    /// a failure of [`ScheduledSeverity::Degraded`], counted and reported as [`Self::Failed`] is.
    /// `code` and `text` as for `Failed`.
    Degraded {
        /// The stable code.
        code: &'static str,
        /// The operator text.
        text: String,
    },
    /// It failed: `code` is stable, `text` operator text the product builds for storage (cut to
    /// its column; never an error chain). A panic is `Failed { code: "panic", .. }`.
    Failed {
        /// The stable code.
        code: &'static str,
        /// The operator text.
        text: String,
    },
}

/// How bad a failing scheduled task's last run was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduledSeverity {
    /// It ran and found the system degraded ([`ScheduledRunOutcome::Degraded`]).
    Degraded,
    /// It failed ([`ScheduledRunOutcome::Failed`]).
    Failed,
}

/// Whether a scheduled task is failing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduledHealth {
    /// Its last run did not fail (or it never ran).
    Healthy,
    /// Its last `consecutive` runs failed, the first of them finishing at `since`, the last with
    /// `severity`.
    Failing {
        /// When the failure run's first run finished.
        since: DateTime<Utc>,
        /// How many runs in a row failed.
        consecutive: NonZeroU32,
        /// How bad the last run was.
        severity: ScheduledSeverity,
    },
}

/// A scheduled task's run state: every stored dimension a transition reads or writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScheduledRunState {
    /// Whether it is failing.
    pub health: ScheduledHealth,
    /// When a run last did work.
    pub last_worked_at: Option<DateTime<Utc>>,
}

/// One event of a scheduled task's runs: what a transition writes
/// ([`ScheduledRunTransition::events`]) and what an operator reads back
/// (`ScheduledTaskEvent::kind`). Only edges and runs that did work are events: an idle run of a
/// healthy task, or another failure of a failing one, writes none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScheduledRunEvent {
    /// A run did work.
    Worked {
        /// What it did.
        summary: String,
    },
    /// A failure run started: its first run found the system degraded.
    Degraded {
        /// The stable code.
        code: String,
        /// The operator text.
        text: String,
    },
    /// A failure run started: its first run failed.
    Failed {
        /// The stable code.
        code: String,
        /// The operator text.
        text: String,
    },
    /// A failure run ended: a run did not fail after `failures` that did.
    Recovered {
        /// How many runs failed.
        failures: NonZeroU32,
    },
}

/// What one finished run does to a scheduled task's run state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduledRunTransition {
    /// The state after the run.
    pub state: ScheduledRunState,
    /// The events the run writes, in order: none, one, or a recovery and then the run's work.
    pub events: [Option<ScheduledRunEvent>; 2],
}

impl ScheduledRunState {
    /// What a run with `outcome`, finished at `finished_at`, does. Pure: the store reads the
    /// state under the claim's fence and writes what this returns.
    ///
    /// | state | outcome | next | events |
    /// | --- | --- | --- | --- |
    /// | Healthy | Idle | Healthy | none |
    /// | Healthy | Worked | Healthy, `last_worked_at` = finished | `worked` |
    /// | Healthy | Failed | Failing { since = finished, 1, Failed } | `failed` |
    /// | Healthy | Degraded | Failing { since = finished, 1, Degraded } | `degraded` |
    /// | Failing { n } | Failed or Degraded | Failing { n + 1, its severity } | none |
    /// | Failing { n } | Idle | Healthy | `recovered(n)` |
    /// | Failing { n } | Worked | Healthy, `last_worked_at` = finished | `recovered(n)`, `worked` |
    #[must_use]
    pub fn next(
        &self,
        outcome: &ScheduledRunOutcome,
        finished_at: DateTime<Utc>,
    ) -> ScheduledRunTransition {
        let (severity, code, text) = match outcome {
            ScheduledRunOutcome::Idle => return self.healthy(None),
            ScheduledRunOutcome::Worked { summary } => {
                return Self {
                    last_worked_at: Some(finished_at),
                    ..*self
                }
                .healthy(Some(ScheduledRunEvent::Worked {
                    summary: summary.clone(),
                }));
            }
            ScheduledRunOutcome::Degraded { code, text } => {
                (ScheduledSeverity::Degraded, code, text)
            }
            ScheduledRunOutcome::Failed { code, text } => (ScheduledSeverity::Failed, code, text),
        };
        let (health, event) = match self.health {
            ScheduledHealth::Healthy => (
                ScheduledHealth::Failing {
                    since: finished_at,
                    consecutive: NonZeroU32::MIN,
                    severity,
                },
                Some(failure_started(severity, code, text)),
            ),
            ScheduledHealth::Failing {
                since, consecutive, ..
            } => (
                ScheduledHealth::Failing {
                    since,
                    consecutive: consecutive.saturating_add(1),
                    severity,
                },
                None,
            ),
        };
        ScheduledRunTransition {
            state: Self { health, ..*self },
            events: [event, None],
        }
    }

    /// The transition to healthy from `self` (with the run's `last_worked_at` already set): a
    /// recovery first when it was failing, then the run's own `event`.
    fn healthy(self, event: Option<ScheduledRunEvent>) -> ScheduledRunTransition {
        let events = match self.health {
            ScheduledHealth::Healthy => [event, None],
            ScheduledHealth::Failing { consecutive, .. } => [
                Some(ScheduledRunEvent::Recovered {
                    failures: consecutive,
                }),
                event,
            ],
        };
        ScheduledRunTransition {
            state: Self {
                health: ScheduledHealth::Healthy,
                ..self
            },
            events,
        }
    }
}

/// The event that starts a failure run of `severity`.
fn failure_started(severity: ScheduledSeverity, code: &str, text: &str) -> ScheduledRunEvent {
    let (code, text) = (code.to_owned(), text.to_owned());
    match severity {
        ScheduledSeverity::Degraded => ScheduledRunEvent::Degraded { code, text },
        ScheduledSeverity::Failed => ScheduledRunEvent::Failed { code, text },
    }
}

#[cfg(test)]
mod tests;
