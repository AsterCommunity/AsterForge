//! The only transition function of the task lifecycle.

use std::num::NonZeroU32;
use std::time::Duration;

use aster_forge_utils::time::LATEST_STORABLE;
use chrono::{DateTime, Utc};

use super::{
    ProcessingToken, TaskEffects, TaskEvent, TaskFailureRetry, TaskLeaseEffect, TaskNotify,
    TaskOutcome, TaskPhase, TaskQuarantine, TaskRefusal, TaskSetAside, TaskState, TaskTransition,
};
use crate::{LeaseTtl, TaskRetryClass};

impl TaskState {
    /// What `event` does to the task at `now`: the next state and what the executor does around
    /// its write, or why nothing changes. Pure: the executor reads the state under the task's row
    /// lock and reads `now` after that lock, then writes what this returns.
    ///
    /// A worker event (`Heartbeat`, `Progress`, `Succeed`, `Fail`, `Release`,
    /// `AcknowledgeCancel`, `FinishFailed`) whose token is not the task's is
    /// [`TaskRefusal::Stale`]; with the task's token it is refused as `Stale` once the task is
    /// queued again, as [`TaskRefusal::Finished`] once it ended, and every outcome but an
    /// acknowledgement or a failed finish as [`TaskRefusal::CancellationRequested`] while a
    /// cancellation is pending: a requested cancellation is never overwritten.
    #[must_use]
    pub fn next(&self, event: &TaskEvent, now: DateTime<Utc>) -> TaskTransition {
        match *event {
            TaskEvent::Claim { lease_ttl } => self.claim(lease_ttl, now),
            TaskEvent::Heartbeat { token, lease_ttl } => self.heartbeat(token, lease_ttl, now),
            TaskEvent::Progress { token, lease_ttl } => self.renew(token, lease_ttl, now),
            TaskEvent::Succeed { token } => {
                self.held(token).map_or_else(TaskTransition::Refused, |()| {
                    self.applied(
                        TaskPhase::Succeeded { finished_at: now },
                        self.attempts,
                        ended(TaskNotify::Nobody, Some(TaskOutcome::Succeeded)),
                    )
                })
            }
            TaskEvent::Fail {
                token,
                class,
                max_attempts,
                retry_delay,
            } => self.held(token).map_or_else(TaskTransition::Refused, |()| {
                self.fail(class, max_attempts, retry_delay, now)
            }),
            TaskEvent::Release { token } => {
                self.held(token).map_or_else(TaskTransition::Refused, |()| {
                    self.applied(
                        TaskPhase::Retry { due: now },
                        self.attempts,
                        ended(TaskNotify::Consumers, None),
                    )
                })
            }
            TaskEvent::AcknowledgeCancel { token } => self.acknowledge_cancel(token, now),
            TaskEvent::FinishFailed {
                token,
                max_attempts,
                retry_delay,
            } => self.finish_failed(token, max_attempts, retry_delay, now),
            TaskEvent::RequestCancel => self.request_cancel(now),
            TaskEvent::ManualRetry => match self.set_aside {
                TaskSetAside::ForFinish => self.readmit(now),
                TaskSetAside::No => self.manual_retry(now),
            },
            TaskEvent::Purge { finished_before } => match self.phase.finished_at() {
                Some(finished_at) if finished_at < finished_before => TaskTransition::Purged,
                Some(_) | None => TaskTransition::Refused(TaskRefusal::Retained),
            },
        }
    }

    fn claim(&self, lease_ttl: LeaseTtl, now: DateTime<Utc>) -> TaskTransition {
        let lease_expires_at = lease_ttl.expires_at(now);
        let phase = match self.phase {
            TaskPhase::Pending { due } | TaskPhase::Retry { due } => {
                if due > now {
                    return TaskTransition::Refused(TaskRefusal::NotDue);
                }
                TaskPhase::Processing { lease_expires_at }
            }
            // An abandoned worker's task is reclaimed; a pending cancellation stays pending, for
            // the new worker to acknowledge.
            TaskPhase::Processing {
                lease_expires_at: held,
            }
            | TaskPhase::Canceling {
                lease_expires_at: held,
            } if held > now => {
                return TaskTransition::Refused(TaskRefusal::Leased);
            }
            TaskPhase::Processing { .. } => TaskPhase::Processing { lease_expires_at },
            TaskPhase::Canceling { .. } => TaskPhase::Canceling { lease_expires_at },
            TaskPhase::Succeeded { .. } | TaskPhase::Failed { .. } | TaskPhase::Canceled { .. } => {
                return TaskTransition::Refused(TaskRefusal::Finished);
            }
        };
        let Some(token) = self.token.next() else {
            return TaskTransition::Refused(TaskRefusal::TokenExhausted);
        };
        TaskTransition::Applied {
            state: Self {
                phase,
                token,
                attempts: self.attempts,
                set_aside: self.set_aside,
            },
            effects: TaskEffects {
                lease: TaskLeaseEffect::Taken,
                notify: TaskNotify::Nobody,
                outcome: None,
                quarantine: TaskQuarantine::No,
            },
        }
    }

    /// A heartbeat renews the lease of a worker that still holds the task, a requested
    /// cancellation included: a handler that has not stopped yet keeps its lease (so no second
    /// worker runs the task beside it) until it returns and the cancellation is acknowledged.
    fn heartbeat(
        &self,
        token: ProcessingToken,
        lease_ttl: LeaseTtl,
        now: DateTime<Utc>,
    ) -> TaskTransition {
        match self.phase {
            TaskPhase::Canceling { .. } if token == self.token => self.applied(
                TaskPhase::Canceling {
                    lease_expires_at: lease_ttl.expires_at(now),
                },
                self.attempts,
                TaskEffects {
                    lease: TaskLeaseEffect::Renewed,
                    notify: TaskNotify::Nobody,
                    outcome: None,
                    quarantine: TaskQuarantine::No,
                },
            ),
            TaskPhase::Pending { .. }
            | TaskPhase::Retry { .. }
            | TaskPhase::Processing { .. }
            | TaskPhase::Canceling { .. }
            | TaskPhase::Succeeded { .. }
            | TaskPhase::Failed { .. }
            | TaskPhase::Canceled { .. } => self.renew(token, lease_ttl, now),
        }
    }

    fn renew(
        &self,
        token: ProcessingToken,
        lease_ttl: LeaseTtl,
        now: DateTime<Utc>,
    ) -> TaskTransition {
        match self.held(token) {
            Ok(()) => self.applied(
                TaskPhase::Processing {
                    lease_expires_at: lease_ttl.expires_at(now),
                },
                self.attempts,
                TaskEffects {
                    lease: TaskLeaseEffect::Renewed,
                    notify: TaskNotify::Nobody,
                    outcome: None,
                    quarantine: TaskQuarantine::No,
                },
            ),
            Err(refusal) => TaskTransition::Refused(refusal),
        }
    }

    fn fail(
        &self,
        class: TaskRetryClass,
        max_attempts: NonZeroU32,
        retry_delay: Duration,
        now: DateTime<Utc>,
    ) -> TaskTransition {
        let attempts = self.attempts.saturating_add(1);
        if class.should_auto_retry() && attempts < max_attempts.get() {
            self.applied(
                TaskPhase::Retry {
                    due: retry_due(now, retry_delay),
                },
                attempts,
                ended(TaskNotify::Consumers, None),
            )
        } else {
            self.applied(
                TaskPhase::Failed {
                    finished_at: now,
                    retry: TaskFailureRetry::of(class),
                },
                attempts,
                ended(TaskNotify::Nobody, Some(TaskOutcome::Failed)),
            )
        }
    }

    fn acknowledge_cancel(&self, token: ProcessingToken, now: DateTime<Utc>) -> TaskTransition {
        if token != self.token {
            return TaskTransition::Refused(TaskRefusal::Stale);
        }
        match self.phase {
            TaskPhase::Canceling { .. } => self.applied(
                TaskPhase::Canceled { finished_at: now },
                self.attempts,
                ended(TaskNotify::Nobody, Some(TaskOutcome::Canceled)),
            ),
            TaskPhase::Processing { .. } => TaskTransition::Refused(TaskRefusal::NotRequested),
            TaskPhase::Pending { .. } | TaskPhase::Retry { .. } => {
                TaskTransition::Refused(TaskRefusal::Stale)
            }
            TaskPhase::Succeeded { .. } | TaskPhase::Failed { .. } | TaskPhase::Canceled { .. } => {
                TaskTransition::Refused(TaskRefusal::Finished)
            }
        }
    }

    fn request_cancel(&self, now: DateTime<Utc>) -> TaskTransition {
        let requested = |notify| TaskEffects {
            lease: TaskLeaseEffect::Unchanged,
            notify,
            outcome: None,
            quarantine: TaskQuarantine::No,
        };
        match self.phase {
            // Nobody holds it: a consumer claims it now and finishes the cancellation (the kind's
            // `on_finished_in` runs there, the one finish path), without running the handler.
            TaskPhase::Pending { .. } | TaskPhase::Retry { .. } => self.applied(
                TaskPhase::Canceling {
                    lease_expires_at: now,
                },
                self.attempts,
                requested(TaskNotify::Consumers),
            ),
            // Its worker stops at its next checkpoint or heartbeat and acknowledges it.
            TaskPhase::Processing { lease_expires_at } => self.applied(
                TaskPhase::Canceling { lease_expires_at },
                self.attempts,
                requested(TaskNotify::Nobody),
            ),
            TaskPhase::Canceling { .. } | TaskPhase::Canceled { .. } => {
                TaskTransition::Refused(TaskRefusal::AlreadyRequested)
            }
            TaskPhase::Succeeded { .. } | TaskPhase::Failed { .. } => {
                TaskTransition::Refused(TaskRefusal::Finished)
            }
        }
    }

    fn manual_retry(&self, now: DateTime<Utc>) -> TaskTransition {
        match self.phase {
            TaskPhase::Failed {
                retry: TaskFailureRetry::Manual,
                ..
            } => self.applied(
                TaskPhase::Pending { due: now },
                0,
                TaskEffects {
                    lease: TaskLeaseEffect::Unchanged,
                    notify: TaskNotify::Consumers,
                    outcome: None,
                    quarantine: TaskQuarantine::No,
                },
            ),
            TaskPhase::Failed {
                retry: TaskFailureRetry::Never,
                ..
            } => TaskTransition::Refused(TaskRefusal::NotRetryable),
            TaskPhase::Pending { .. }
            | TaskPhase::Retry { .. }
            | TaskPhase::Processing { .. }
            | TaskPhase::Canceling { .. }
            | TaskPhase::Succeeded { .. }
            | TaskPhase::Canceled { .. } => TaskTransition::Refused(TaskRefusal::NotFailed),
        }
    }

    fn finish_failed(
        &self,
        token: ProcessingToken,
        max_attempts: NonZeroU32,
        retry_delay: Duration,
        now: DateTime<Utc>,
    ) -> TaskTransition {
        if token != self.token {
            return TaskTransition::Refused(TaskRefusal::Stale);
        }
        let due = retry_due(now, retry_delay);
        let (phase, notify) = match self.phase {
            TaskPhase::Processing { .. } => (TaskPhase::Retry { due }, TaskNotify::Consumers),
            TaskPhase::Canceling { .. } => (
                TaskPhase::Canceling {
                    lease_expires_at: due,
                },
                TaskNotify::Nobody,
            ),
            TaskPhase::Pending { .. } | TaskPhase::Retry { .. } => {
                return TaskTransition::Refused(TaskRefusal::Stale);
            }
            TaskPhase::Succeeded { .. } | TaskPhase::Failed { .. } | TaskPhase::Canceled { .. } => {
                return TaskTransition::Refused(TaskRefusal::Finished);
            }
        };
        let attempts = self.attempts.saturating_add(1);
        let (quarantine, notify) = if attempts < max_attempts.get() {
            (TaskQuarantine::No, notify)
        } else {
            (TaskQuarantine::SetAside, TaskNotify::Nobody)
        };
        self.applied(
            phase,
            attempts,
            TaskEffects {
                lease: TaskLeaseEffect::Ended,
                notify,
                outcome: None,
                quarantine,
            },
        )
    }

    /// An operator's retry of a task set aside for its finish readmits it: claimable now, its
    /// attempts reset, the mark lifted.
    fn readmit(&self, now: DateTime<Utc>) -> TaskTransition {
        let phase = match self.phase {
            TaskPhase::Retry { .. } => TaskPhase::Retry { due: now },
            TaskPhase::Canceling { .. } => TaskPhase::Canceling {
                lease_expires_at: now,
            },
            TaskPhase::Pending { .. }
            | TaskPhase::Processing { .. }
            | TaskPhase::Succeeded { .. }
            | TaskPhase::Failed { .. }
            | TaskPhase::Canceled { .. } => {
                return TaskTransition::Refused(TaskRefusal::NotFailed);
            }
        };
        self.applied(
            phase,
            0,
            TaskEffects {
                lease: TaskLeaseEffect::Unchanged,
                notify: TaskNotify::Consumers,
                outcome: None,
                quarantine: TaskQuarantine::Lift,
            },
        )
    }

    /// Whether a worker with `token` still holds the task for an outcome: the executor's
    /// refusal of a worker event, and the product transaction's fence.
    pub(crate) fn held(&self, token: ProcessingToken) -> Result<(), TaskRefusal> {
        if token != self.token {
            return Err(TaskRefusal::Stale);
        }
        match self.phase {
            TaskPhase::Processing { .. } => Ok(()),
            TaskPhase::Canceling { .. } => Err(TaskRefusal::CancellationRequested),
            TaskPhase::Pending { .. } | TaskPhase::Retry { .. } => Err(TaskRefusal::Stale),
            TaskPhase::Succeeded { .. } | TaskPhase::Failed { .. } | TaskPhase::Canceled { .. } => {
                Err(TaskRefusal::Finished)
            }
        }
    }

    /// The state with `phase` and `attempts`, the token unchanged (only a claim changes it).
    const fn applied(
        &self,
        phase: TaskPhase,
        attempts: u32,
        effects: TaskEffects,
    ) -> TaskTransition {
        TaskTransition::Applied {
            state: Self {
                phase,
                token: self.token,
                attempts,
                set_aside: match effects.quarantine {
                    TaskQuarantine::SetAside => TaskSetAside::ForFinish,
                    TaskQuarantine::Lift => TaskSetAside::No,
                    TaskQuarantine::No => self.set_aside,
                },
            },
            effects,
        }
    }
}

/// The effects of a worker outcome: the lease ends.
const fn ended(notify: TaskNotify, outcome: Option<TaskOutcome>) -> TaskEffects {
    TaskEffects {
        lease: TaskLeaseEffect::Ended,
        notify,
        outcome,
        quarantine: TaskQuarantine::No,
    }
}

/// When an automatic retry is due: `now` plus the delay, capped at [`LATEST_STORABLE`] so every
/// backend stores it.
fn retry_due(now: DateTime<Utc>, retry_delay: Duration) -> DateTime<Utc> {
    chrono::TimeDelta::from_std(retry_delay)
        .ok()
        .and_then(|delay| now.checked_add_signed(delay))
        .map_or(LATEST_STORABLE, |due| due.min(LATEST_STORABLE))
}
