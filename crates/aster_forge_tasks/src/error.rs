//! Error type used by product-neutral task helpers.

use aster_forge_utils::json::JsonCodecError;

/// Result type returned by shared task helpers.
pub type Result<T> = std::result::Result<T, TaskCoreError>;

/// Error returned by shared task helpers before product-level mapping.
///
/// `Display` is fixed text with task ids, kinds and bounded numbers; a wrapped cause is the
/// `source()`.
#[derive(Debug, thiserror::Error)]
pub enum TaskCoreError {
    /// A task payload or result could not be serialized, or its stored JSON could not be parsed.
    /// The source shows only `serde_json`'s category and position: its own text can quote payload
    /// values ([`JsonCodecError::serde_error`] returns it, never to be logged).
    #[error("{step} of a {kind} task failed")]
    Codec {
        /// What was being encoded or decoded.
        step: TaskCodecStep,
        /// The task kind, as the product displays it.
        kind: String,
        /// The persisted task, when the value was read from one.
        task_id: Option<i64>,
        /// The redacted `serde_json` error.
        #[source]
        source: JsonCodecError,
    },
    /// A stored task is not of the kind the spec decoding it handles.
    #[error("task #{task_id} is not a {kind} task")]
    KindMismatch {
        /// The persisted task.
        task_id: i64,
        /// The kind the spec handles, as the product displays it.
        kind: String,
    },
    /// The task's processing token is already `i64::MAX`, so it cannot be claimed again.
    #[error("task #{task_id} processing token overflows")]
    ProcessingTokenOverflow {
        /// The persisted task.
        task_id: i64,
    },
    /// The product's claim store returned more claims than were requested.
    #[error("the claim store returned {claimed} claims for {max_claim} free slots")]
    ClaimOverCapacity {
        /// How many claims the store returned.
        claimed: usize,
        /// How many the request allowed.
        max_claim: usize,
    },
    /// The product's claim store returned a claim outside the requested lane or kinds, with a
    /// mismatched lease, or twice.
    #[error("the claim store returned an invalid or duplicate claim for task #{task_id}")]
    InvalidClaim {
        /// The task of the refused claim.
        task_id: i64,
    },
    /// A step key is not among the task's steps.
    #[error("task step {key} not found")]
    UnknownStep {
        /// The step key.
        key: String,
    },
    /// A claimed-task execution configuration whose first heartbeat would come after the
    /// in-memory renewal timeout (`lease_ttl - heartbeat_interval`), or whose heartbeat interval
    /// is zero: every task would stop as timed out while the store is healthy. The heartbeat must
    /// come at most every half lease.
    #[error(
        "a {heartbeat_interval_ms} ms heartbeat cannot renew a {lease_ttl_secs} s task lease in time"
    )]
    HeartbeatTooSlow {
        /// The configured heartbeat interval, in milliseconds.
        heartbeat_interval_ms: u64,
        /// The configured lease, in seconds.
        lease_ttl_secs: u64,
    },
    /// A handler's lane was not added to the queue's consumers.
    #[error("the {kind} task handler runs on lane {lane}, which the consumers do not declare")]
    LaneUndeclared {
        /// The handler's kind.
        kind: &'static str,
        /// Its lane.
        lane: &'static str,
    },
    /// Two handlers were added for one kind.
    #[error("two task handlers were added for kind {kind}")]
    KindRegisteredTwice {
        /// The kind.
        kind: &'static str,
    },
    /// A lane was added that no handler runs on.
    #[error("no task handler runs on lane {lane}")]
    LaneUnused {
        /// The lane.
        lane: &'static str,
    },
    /// The consumer's drain and cancellation timeouts add up to more than `max_hours`.
    #[error("the task consumer's shutdown budget exceeds {max_hours} hours")]
    ShutdownBudgetTooLong {
        /// The most hours allowed.
        max_hours: u64,
    },
    /// Filesystem work for a task failed.
    #[error("{operation} failed")]
    Io {
        /// What was being done, such as `creating the task temp dir`.
        operation: &'static str,
        /// The I/O error.
        #[source]
        source: std::io::Error,
    },
    /// The current worker lost its processing lease to another worker.
    #[error("background task lease lost for task #{task_id} with token {processing_token}")]
    LeaseLost {
        /// Persisted task identifier.
        task_id: i64,
        /// Processing token owned by the current worker.
        processing_token: i64,
    },
    /// The current worker did not renew its processing lease before the safety deadline.
    #[error(
        "background task lease renewal timed out for task #{task_id} with token {processing_token}"
    )]
    LeaseRenewalTimedOut {
        /// Persisted task identifier.
        task_id: i64,
        /// Processing token owned by the current worker.
        processing_token: i64,
    },
    /// A user requested cooperative task cancellation; already committed effects remain.
    #[error(
        "background task cancellation requested for task #{task_id} with token {processing_token}"
    )]
    CancellationRequested {
        /// Persisted task identifier.
        task_id: i64,
        /// Processing token owned by the current worker.
        processing_token: i64,
    },
    /// The current worker observed shutdown and should release its processing lease.
    #[error(
        "background task worker shutdown requested for task #{task_id} with token {processing_token}"
    )]
    WorkerShutdownRequested {
        /// Persisted task identifier.
        task_id: i64,
        /// Processing token owned by the current worker.
        processing_token: i64,
    },
}

impl TaskCoreError {
    /// Returns whether this error means the current worker lost its lease.
    #[must_use]
    pub const fn is_task_lease_lost(&self) -> bool {
        matches!(self, Self::LeaseLost { .. })
    }

    /// Returns whether this error means the current worker's lease renewal timed out.
    #[must_use]
    pub const fn is_task_lease_renewal_timed_out(&self) -> bool {
        matches!(self, Self::LeaseRenewalTimedOut { .. })
    }

    /// Returns whether the logical task has a persisted user cancellation request.
    #[must_use]
    pub const fn is_task_cancellation_requested(&self) -> bool {
        matches!(self, Self::CancellationRequested { .. })
    }

    /// Returns whether this error means the current worker should stop for shutdown.
    #[must_use]
    pub const fn is_task_worker_shutdown_requested(&self) -> bool {
        matches!(self, Self::WorkerShutdownRequested { .. })
    }
}

/// What [`TaskCoreError::Codec`] was encoding or decoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TaskCodecStep {
    /// Serializing a typed payload.
    #[error("serializing the payload")]
    SerializePayload,
    /// Serializing a typed result.
    #[error("serializing the result")]
    SerializeResult,
    /// Parsing a stored payload.
    #[error("parsing the stored payload")]
    ParsePayload,
    /// Parsing a stored result.
    #[error("parsing the stored result")]
    ParseResult,
}
