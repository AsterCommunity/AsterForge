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
    /// It failed: `code` is stable, `text` operator text the product builds for storage (cut to
    /// its column; never an error chain). A panic is `Failed { code: "panic", .. }`.
    Failed {
        /// The stable code.
        code: &'static str,
        /// The operator text.
        text: String,
    },
}

/// Whether a scheduled task is failing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduledHealth {
    /// Its last run did not fail (or it never ran).
    Healthy,
    /// Its last `consecutive` runs failed, the first of them finishing at `since`.
    Failing {
        /// When the failure run's first run finished.
        since: DateTime<Utc>,
        /// How many runs in a row failed.
        consecutive: NonZeroU32,
    },
}

/// A scheduled task's run state: every stored dimension a transition reads.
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
    /// | Healthy | Failed | Failing { since = finished, 1 } | `failed` |
    /// | Failing { n } | Failed | Failing { n + 1 } | none |
    /// | Failing { n } | Idle | Healthy | `recovered(n)` |
    /// | Failing { n } | Worked | Healthy, `last_worked_at` = finished | `recovered(n)`, `worked` |
    #[must_use]
    pub fn next(
        &self,
        outcome: &ScheduledRunOutcome,
        finished_at: DateTime<Utc>,
    ) -> ScheduledRunTransition {
        let worked_state = Self {
            health: ScheduledHealth::Healthy,
            last_worked_at: Some(finished_at),
        };
        let worked = |summary: &String| ScheduledRunEvent::Worked {
            summary: summary.clone(),
        };
        let (state, events) = match (self.health, outcome) {
            (ScheduledHealth::Healthy, ScheduledRunOutcome::Idle) => (*self, [None, None]),
            (ScheduledHealth::Healthy, ScheduledRunOutcome::Worked { summary }) => {
                (worked_state, [Some(worked(summary)), None])
            }
            (ScheduledHealth::Healthy, ScheduledRunOutcome::Failed { code, text }) => (
                Self {
                    health: ScheduledHealth::Failing {
                        since: finished_at,
                        consecutive: NonZeroU32::MIN,
                    },
                    ..*self
                },
                [
                    Some(ScheduledRunEvent::Failed {
                        code: (*code).to_owned(),
                        text: text.clone(),
                    }),
                    None,
                ],
            ),
            (
                ScheduledHealth::Failing { since, consecutive },
                ScheduledRunOutcome::Failed { .. },
            ) => (
                Self {
                    health: ScheduledHealth::Failing {
                        since,
                        consecutive: consecutive.saturating_add(1),
                    },
                    ..*self
                },
                [None, None],
            ),
            (ScheduledHealth::Failing { consecutive, .. }, ScheduledRunOutcome::Idle) => (
                Self {
                    health: ScheduledHealth::Healthy,
                    ..*self
                },
                [
                    Some(ScheduledRunEvent::Recovered {
                        failures: consecutive,
                    }),
                    None,
                ],
            ),
            (
                ScheduledHealth::Failing { consecutive, .. },
                ScheduledRunOutcome::Worked { summary },
            ) => (
                worked_state,
                [
                    Some(ScheduledRunEvent::Recovered {
                        failures: consecutive,
                    }),
                    Some(worked(summary)),
                ],
            ),
        };
        ScheduledRunTransition { state, events }
    }
}

#[cfg(test)]
mod tests;
