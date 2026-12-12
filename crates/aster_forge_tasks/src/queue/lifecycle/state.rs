//! A task's lifecycle state: every stored dimension a transition reads.

use chrono::{DateTime, Utc};

use crate::{TaskRetryClass, TaskStatus};

/// The token a claim writes on a task: a worker's writes count only while the stored token is
/// still the one its claim wrote. Only a claim changes it, by exactly one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProcessingToken(i64);

impl ProcessingToken {
    /// The token as stored.
    #[must_use]
    pub const fn new(value: i64) -> Self {
        Self(value)
    }

    /// The stored value.
    #[must_use]
    pub const fn get(self) -> i64 {
        self.0
    }

    /// The token the next claim writes; `None` once the column is exhausted.
    #[must_use]
    pub const fn next(self) -> Option<Self> {
        match self.0.checked_add(1) {
            Some(next) => Some(Self(next)),
            None => None,
        }
    }
}

/// Whether a permanently failed task may be retried by an operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TaskFailureRetry {
    /// An operator may queue it again ([`TaskEvent::ManualRetry`](crate::TaskEvent::ManualRetry)).
    Manual,
    /// The failure is final.
    Never,
}

impl TaskFailureRetry {
    /// What a failure of `class` allows once it is permanent: automatic and manual classes allow
    /// a manual retry.
    #[must_use]
    pub const fn of(class: TaskRetryClass) -> Self {
        if class.can_manual_retry() {
            Self::Manual
        } else {
            Self::Never
        }
    }

    /// The stable lowercase wire value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Never => "never",
        }
    }
}

/// Where a task is in its lifecycle, with the times that status reads. A lease time exists
/// exactly while the task is `Processing` or `Canceling`, and a finish time exactly once the
/// task ended: the shape makes any other combination unrepresentable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskPhase {
    /// Queued, never failed since it was queued (or queued again by an operator): due at `due`.
    Pending {
        /// When a consumer may claim it.
        due: DateTime<Utc>,
    },
    /// Queued again after an automatically retried failure or a release: due at `due`.
    Retry {
        /// When a consumer may claim it.
        due: DateTime<Utc>,
    },
    /// Claimed by a worker whose lease ends at `lease_expires_at`, unless renewed.
    Processing {
        /// When another consumer may reclaim it.
        lease_expires_at: DateTime<Utc>,
    },
    /// A cancellation was requested: the worker holding the task stops and acknowledges it, or,
    /// once no worker holds it (it was queued, its worker's lease ended, or finishing failed),
    /// the next claim finishes it without running the handler.
    Canceling {
        /// When a consumer may claim it to finish the cancellation: the end of its worker's
        /// lease, the request's time for a queued task, or after a failed finish's delay.
        lease_expires_at: DateTime<Utc>,
    },
    /// Finished successfully.
    Succeeded {
        /// When it finished.
        finished_at: DateTime<Utc>,
    },
    /// Failed for good.
    Failed {
        /// When it finished.
        finished_at: DateTime<Utc>,
        /// Whether an operator may queue it again.
        retry: TaskFailureRetry,
    },
    /// Canceled before it finished.
    Canceled {
        /// When it finished.
        finished_at: DateTime<Utc>,
    },
}

impl TaskPhase {
    /// The phase's status, as stored and shown.
    #[must_use]
    pub const fn status(self) -> TaskStatus {
        match self {
            Self::Pending { .. } => TaskStatus::Pending,
            Self::Retry { .. } => TaskStatus::Retry,
            Self::Processing { .. } => TaskStatus::Processing,
            Self::Canceling { .. } => TaskStatus::Canceling,
            Self::Succeeded { .. } => TaskStatus::Succeeded,
            Self::Failed { .. } => TaskStatus::Failed,
            Self::Canceled { .. } => TaskStatus::Canceled,
        }
    }

    /// When the lease ends, while a worker holds the task.
    #[must_use]
    pub const fn lease_expires_at(self) -> Option<DateTime<Utc>> {
        match self {
            Self::Processing { lease_expires_at } | Self::Canceling { lease_expires_at } => {
                Some(lease_expires_at)
            }
            Self::Pending { .. }
            | Self::Retry { .. }
            | Self::Succeeded { .. }
            | Self::Failed { .. }
            | Self::Canceled { .. } => None,
        }
    }

    /// When the task finished, once it did.
    #[must_use]
    pub const fn finished_at(self) -> Option<DateTime<Utc>> {
        match self {
            Self::Succeeded { finished_at }
            | Self::Failed { finished_at, .. }
            | Self::Canceled { finished_at } => Some(finished_at),
            Self::Pending { .. }
            | Self::Retry { .. }
            | Self::Processing { .. }
            | Self::Canceling { .. } => None,
        }
    }
}

/// A task's lifecycle state: its phase, the token its last claim wrote, and how many attempts
/// counted. [`Self::next`] is the only transition function.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskState {
    /// Where the task is.
    pub phase: TaskPhase,
    /// The token the last claim wrote (the initial one before any claim).
    pub token: ProcessingToken,
    /// Finished attempts that counted: failures since it was queued. A release, a lost lease and
    /// a cancellation do not count.
    pub attempts: u32,
    /// Whether it is set aside because finishing it failed on every attempt: claims skip it
    /// until an operator's retry readmits it.
    pub set_aside: TaskSetAside,
}

/// Whether a task is set aside for its finish ([`TaskQuarantine::SetAside`]).
///
/// [`TaskQuarantine::SetAside`]: crate::TaskQuarantine::SetAside
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TaskSetAside {
    /// It is claimable as its phase says.
    No,
    /// Finishing it failed on every attempt; an operator's retry readmits it.
    ForFinish,
}

impl TaskState {
    /// A task just queued, due at `due`.
    #[must_use]
    pub const fn queued(due: DateTime<Utc>) -> Self {
        Self {
            phase: TaskPhase::Pending { due },
            token: ProcessingToken::new(0),
            attempts: 0,
            set_aside: TaskSetAside::No,
        }
    }
}
