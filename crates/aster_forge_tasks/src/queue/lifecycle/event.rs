//! What can happen to a task, and who makes it happen.

use std::num::NonZeroU32;
use std::time::Duration;

use chrono::{DateTime, Utc};

use super::ProcessingToken;
use crate::{LeaseTtl, TaskRetryClass};

/// One thing that happens to a task. Worker events carry the token of the claim they act under:
/// a token the task no longer holds is refused as [`TaskRefusal::Stale`](super::TaskRefusal::Stale)
/// and changes nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskEvent {
    /// A consumer claims the task for a worker, with a lease of `lease_ttl` (sent under the lane's
    /// lock, after the lane's quota was checked).
    Claim {
        /// How long the lease lasts without a renewal.
        lease_ttl: LeaseTtl,
    },
    /// The worker's heartbeat renews its lease.
    Heartbeat {
        /// The worker's claim.
        token: ProcessingToken,
        /// How long the renewed lease lasts.
        lease_ttl: LeaseTtl,
    },
    /// The worker records progress (counts, steps, its saved state); it renews the lease too.
    Progress {
        /// The worker's claim.
        token: ProcessingToken,
        /// How long the renewed lease lasts.
        lease_ttl: LeaseTtl,
    },
    /// The worker's handler returned its output.
    Succeed {
        /// The worker's claim.
        token: ProcessingToken,
    },
    /// The worker's handler failed with an error of `class`.
    Fail {
        /// The worker's claim.
        token: ProcessingToken,
        /// How the error may be retried.
        class: TaskRetryClass,
        /// The kind's attempt budget, read when the failure is decided.
        max_attempts: NonZeroU32,
        /// How long after the failure an automatic retry is due.
        retry_delay: Duration,
    },
    /// The worker gives the task back without an outcome: at shutdown, or a claim whose handler
    /// never started. The attempt does not count.
    Release {
        /// The worker's claim.
        token: ProcessingToken,
    },
    /// The worker acknowledges a requested cancellation.
    AcknowledgeCancel {
        /// The worker's claim.
        token: ProcessingToken,
    },
    /// The worker's finishing transaction (its outcome with the kind's `on_finished_in`) rolled
    /// back on a hook error: one attempt counts, and the task waits `retry_delay` to be claimed
    /// again (a requested cancellation stays requested, for the next claim to finish). Once the
    /// attempts reach `max_attempts` it is set aside instead ([`TaskQuarantine::SetAside`]).
    ///
    /// [`TaskQuarantine::SetAside`]: super::TaskQuarantine::SetAside
    FinishFailed {
        /// The worker's claim.
        token: ProcessingToken,
        /// The kind's attempt budget.
        max_attempts: NonZeroU32,
        /// How long after the failure the task is claimable again.
        retry_delay: Duration,
    },
    /// The product asks to cancel the task.
    RequestCancel,
    /// An operator queues a permanently failed task again, its attempts reset.
    ManualRetry,
    /// An operator readmits a task set aside because its finish failed on every attempt
    /// (`TaskQuarantine::SetAside`): it is claimable now, its attempts reset, its mark lifted.
    /// The store sends it for an operator's retry of such a task.
    Readmit,
    /// Retention removes a task that finished before `finished_before`.
    Purge {
        /// The retention boundary.
        finished_before: DateTime<Utc>,
    },
}

impl TaskEvent {
    /// The stable lowercase name, logged as `event` and used in the documentation's table.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Claim { .. } => "claim",
            Self::Heartbeat { .. } => "heartbeat",
            Self::Progress { .. } => "progress",
            Self::Succeed { .. } => "succeed",
            Self::Fail { .. } => "fail",
            Self::Release { .. } => "release",
            Self::AcknowledgeCancel { .. } => "acknowledge_cancel",
            Self::FinishFailed { .. } => "finish_failed",
            Self::RequestCancel => "request_cancel",
            Self::ManualRetry => "manual_retry",
            Self::Readmit => "readmit",
            Self::Purge { .. } => "purge",
        }
    }
}
