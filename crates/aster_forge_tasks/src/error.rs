//! Error type used by product-neutral task helpers.

/// Result type returned by shared task helpers.
pub type Result<T> = std::result::Result<T, TaskCoreError>;

/// Error returned by shared task helpers before product-level mapping.
///
/// `Display` is fixed text with task ids, kinds and bounded numbers; a wrapped cause is the
/// `source()`.
#[derive(Debug, thiserror::Error)]
pub enum TaskCoreError {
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
    /// A scheduled task group's claim TTL is shorter than the one-second minimum: a zero TTL
    /// never claims a firing, and a sub-second one can expire before the renewal loop's first
    /// tick, letting another runtime reclaim the firing while its body still runs.
    #[error("a scheduled task claim TTL must be at least one second")]
    ScheduledClaimTtlTooShort,
    /// The claim could block takeover after a crash for longer than the longest schedule.
    #[error("a scheduled task claim TTL must be at most {max_secs} seconds")]
    ScheduledClaimTtlTooLong {
        /// The longest claim TTL accepted by a leased group, in seconds.
        max_secs: u64,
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
}
