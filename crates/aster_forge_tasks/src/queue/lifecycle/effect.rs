//! What a transition decides: the next state, or why nothing changes, and what the executor does
//! around the write.

use super::TaskState;

/// The result of [`TaskState::next`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskTransition {
    /// Write `state`, then carry out `effects`.
    Applied {
        /// The state to store.
        state: TaskState,
        /// What the executor does around the write.
        effects: TaskEffects,
    },
    /// Delete the task (retention).
    Purged,
    /// Nothing changes, for this reason.
    Refused(TaskRefusal),
}

/// Why an event changes nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TaskRefusal {
    /// The event's token is not the task's: another claim took the task since, or the worker
    /// never held it in this phase. A worker that sees it stops writing.
    Stale,
    /// A cancellation is pending: the worker's outcome is refused and it acknowledges the
    /// cancellation instead.
    CancellationRequested,
    /// The task is queued but not due yet.
    NotDue,
    /// Another worker's lease has not ended.
    Leased,
    /// No cancellation is pending for the worker to acknowledge.
    NotRequested,
    /// A cancellation was already requested, or the task is already canceled.
    AlreadyRequested,
    /// The task has finished.
    Finished,
    /// The task failed for good, and its failure allows no retry.
    NotRetryable,
    /// Only a failed task is retried by an operator.
    NotFailed,
    /// Retention removes only a task that finished before its boundary.
    Retained,
    /// The task's token column is exhausted; it cannot be claimed again.
    TokenExhausted,
}

impl TaskRefusal {
    /// The stable lowercase name, logged as `refusal` and used in the documentation's table.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stale => "stale",
            Self::CancellationRequested => "cancellation_requested",
            Self::NotDue => "not_due",
            Self::Leased => "leased",
            Self::NotRequested => "not_requested",
            Self::AlreadyRequested => "already_requested",
            Self::Finished => "finished",
            Self::NotRetryable => "not_retryable",
            Self::NotFailed => "not_failed",
            Self::Retained => "retained",
            Self::TokenExhausted => "token_exhausted",
        }
    }
}

/// What the executor does around an applied transition's write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskEffects {
    /// What happens to the worker's lease.
    pub lease: TaskLeaseEffect,
    /// Whether consumers are woken after the commit.
    pub notify: TaskNotify,
    /// The task ended: the kind's `on_finished_in` runs in the transaction, and the lease's
    /// scratch directory is removed after the commit.
    pub outcome: Option<TaskOutcome>,
    /// Whether the store sets the task aside, so no claim takes it again.
    pub quarantine: TaskQuarantine,
}

/// Whether a transition sets the task aside ([`TaskEvent::FinishFailed`] once the attempts are
/// spent): the store marks it quarantined, claims skip it, and its `on_finished_in` does not run
/// again. It stays, unpurged and listed, until an operator deals with it.
///
/// [`TaskEvent::FinishFailed`]: crate::TaskEvent::FinishFailed
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TaskQuarantine {
    /// The task stays claimable as its phase says.
    No,
    /// The task is set aside.
    SetAside,
    /// The mark is lifted: the task is claimable again ([`TaskEvent::Readmit`]).
    ///
    /// [`TaskEvent::Readmit`]: crate::TaskEvent::Readmit
    Lift,
}

/// What a transition does to the worker's lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TaskLeaseEffect {
    /// A claim took a new lease.
    Taken,
    /// The lease was renewed: the worker's renewal deadline restarts.
    Renewed,
    /// The lease ended with the worker's outcome, a release or an acknowledged cancellation.
    Ended,
    /// The lease, if any, is untouched.
    Unchanged,
}

/// Whether consumers are woken after the commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TaskNotify {
    /// The transition queued work: notify the consumers.
    Consumers,
    /// Nothing new to claim.
    Nobody,
}

/// How a task ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TaskOutcome {
    /// It succeeded.
    Succeeded,
    /// It failed for good.
    Failed,
    /// It was canceled.
    Canceled,
}

impl TaskOutcome {
    /// The stable lowercase name, logged and recorded as the transition's `status`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Canceled => "canceled",
        }
    }
}
