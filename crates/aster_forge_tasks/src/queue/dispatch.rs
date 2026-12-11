//! Shared dispatcher mechanics and result counters.

use aster_forge_logging::Instrument;

use aster_forge_utils::numbers::duration_to_u64_millis_saturating;

use crate::{LeaseTtl, TaskCoreError, TaskLease, TaskRecord};

/// A product's dispatch lane enum, named in logs by a static name.
///
/// Forge logs the lane a claim runs for as `lane`, a classification field whose value is a static
/// `snake_case` string (`aster_forge_logging::fields`), never the enum's `Debug` output.
pub trait DispatchLane: Copy + Eq + std::fmt::Debug + Send + Sync + 'static {
    /// The lane's stable `snake_case` name, such as `"thumbnail"`.
    fn as_str(self) -> &'static str;
}

/// Product-owned dispatch lane configuration.
///
/// The lane enum and task kind enum stay in product crates, but the scheduler shape is shared:
/// every lane has a process-local concurrency limit, a fixed list of task kinds and an optional
/// shared quota. Product stores own the locking strategy used to atomically enforce that quota.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskLaneConfig<Kind: 'static, Lane> {
    /// Product lane identifier.
    pub lane: Lane,
    /// Product task kinds assigned to this lane.
    pub kinds: &'static [Kind],
    /// Maximum active tasks for this lane in one consumer process.
    pub limit: usize,
    /// Optional shared limit, atomically rechecked by the product store while claiming.
    pub cluster_limit: Option<usize>,
}

/// Candidate task selected for compare-and-swap claiming.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskClaimCandidate {
    /// Index of the task in the originally listed due-task batch.
    pub index: usize,
    /// Persisted task identifier.
    pub task_id: i64,
    /// Processing token that must still be present for the claim to succeed.
    pub expected_processing_token: i64,
    /// Processing token to store when the claim succeeds.
    pub next_processing_token: i64,
}

/// Successfully claimed task metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClaimedTask {
    /// Index of the task in the originally listed due-task batch.
    pub index: usize,
    /// Persisted task identifier.
    pub task_id: i64,
    /// Processing token assigned to the successful claim.
    pub processing_token: i64,
}

/// Minimal task row view required by generic claim logic.
pub trait ClaimableTaskRecord<Kind>: TaskRecord<Kind> {
    /// Current processing token stored on the task row.
    fn processing_token(&self) -> i64;
}

/// One atomic acquisition request. Stores select due rows and perform fenced updates in the
/// same transaction; database adapters may use `FOR UPDATE SKIP LOCKED`.
///
/// It carries no time (#404): the store reads its own `aster_forge_db::clock::Clock` after the
/// locks it takes (the shared quota row first), `now = clock.now(&quota)`, and derives everything
/// from that one reading: due rows (`next_run_at <= now`), reclaimable rows
/// (`lease_ttl.stale_before(now)`) and the new leases' expiry (`lease_ttl.expires_at(now)`).
#[derive(Debug, Clone, Copy)]
pub struct TaskClaimRequest<Kind: 'static, Lane> {
    /// Lane configuration whose quota decides how many rows this lane may claim.
    pub lane: TaskLaneConfig<Kind, Lane>,
    /// Upper bound on tasks claimed in this single atomic acquisition.
    pub max_claim: usize,
    /// The processing lease: claimed leases expire `lease_ttl` after the store's reading, and a
    /// processing task whose heartbeat is older than that may be reclaimed.
    pub lease_ttl: LeaseTtl,
}

/// Product storage adapter for an atomic, capacity-bounded claim. Products own ORM rows, SQL,
/// shared quota authority and the claim's time (read after their locks); Forge owns token
/// arithmetic and result validation.
#[async_trait::async_trait]
pub trait TaskClaimStore<Task, Kind: 'static, Lane>: Sync {
    /// Product error type returned by claim operations.
    type Error: From<TaskCoreError> + Send;
    /// Selects and claims at most `request.max_claim` rows atomically. Returns each pre-claim
    /// snapshot with its newly assigned lease. Shared limits must be rechecked inside this unit.
    async fn claim(
        &self,
        request: TaskClaimRequest<Kind, Lane>,
    ) -> std::result::Result<Vec<(Task, TaskLease)>, Self::Error>;
}

/// Converts locked row snapshots into checked compare-and-swap candidates.
/// # Errors
/// Returns an invalid-value error on a processing-token overflow.
pub fn task_claim_candidates<Task, Kind>(tasks: &[Task]) -> crate::Result<Vec<TaskClaimCandidate>>
where
    Task: ClaimableTaskRecord<Kind>,
{
    tasks
        .iter()
        .enumerate()
        .map(|(index, task)| {
            Ok(TaskClaimCandidate {
                index,
                task_id: task.id(),
                expected_processing_token: task.processing_token(),
                next_processing_token: task
                    .processing_token()
                    .checked_add(1)
                    .ok_or(TaskCoreError::ProcessingTokenOverflow { task_id: task.id() })?,
            })
        })
        .collect()
}

/// Claims due tasks while keeping selection and fenced updates inside the product store, which
/// dates the claim from its own clock after its locks (see [`TaskClaimRequest`]).
/// # Errors
/// Returns storage errors or rejects an invalid/duplicate/over-capacity store result.
pub async fn claim_due_for_lane<Store, Task, Kind, Lane, LaneFn>(
    store: &Store,
    lane_config: TaskLaneConfig<Kind, Lane>,
    available_slots: usize,
    lease_ttl: LeaseTtl,
    task_lane: LaneFn,
) -> std::result::Result<Vec<(Task, TaskLease)>, Store::Error>
where
    Store: TaskClaimStore<Task, Kind, Lane>,
    Task: ClaimableTaskRecord<Kind> + Send + Sync,
    Kind: Copy + Eq + std::fmt::Debug + std::fmt::Display + Send + Sync + 'static,
    Lane: DispatchLane,
    LaneFn: Fn(Kind) -> Lane,
{
    let span = aster_forge_logging::span!(
        TRACE,
        "lane_claim",
        lane = lane_config.lane.as_str(),
        local_limit = lane_config.limit,
        available_slots
    );
    async move {
        let max_claim = available_slots.min(lane_config.limit);
        if max_claim == 0 {
            aster_forge_logging::trace!(reason = "local_capacity", "lane claim skipped");
            return Ok(Vec::new());
        }
        let request = TaskClaimRequest {
            lane: lane_config,
            max_claim,
            lease_ttl,
        };
        let started = std::time::Instant::now();
        let result = store.claim(request).await;
        let elapsed_ms = duration_to_u64_millis_saturating(started.elapsed());
        let claimed = match result {
            Ok(claimed) => {
                aster_forge_logging::trace!(elapsed_ms, claimed = claimed.len(), "lane claim store returned");
                claimed
            },
            Err(error) => {
                // Returned to the caller, which decides how to report it (#294 P1).
                aster_forge_logging::debug!(elapsed_ms, error_kind = "claim_store_error", "lane claim store failed");
                return Err(error);
            }
        };
        if claimed.len() > max_claim {
            return Err(TaskCoreError::ClaimOverCapacity { claimed: claimed.len(), max_claim }.into());
        }
        let mut seen = std::collections::HashSet::new();
        for (task, lease) in &claimed {
            if task_lane(task.kind()) != lane_config.lane
                || !lane_config.kinds.contains(&task.kind())
                || lease.task_id != task.id()
                || task.processing_token().checked_add(1) != Some(lease.processing_token)
                || !seen.insert(task.id())
            {
                // Returned to the caller (#294 P1).
                aster_forge_logging::debug!(
                    task_id = task.id(),
                    reason = "invalid_claim",
                    "lane claim contract rejected"
                );
                return Err(TaskCoreError::InvalidClaim { task_id: task.id() }.into());
            }
        }
        for (task, lease) in &claimed {
            aster_forge_logging::debug!(task_id = task.id(), task_kind = %task.kind(), processing_token = lease.processing_token, "task lease claimed");
        }
        Ok(claimed)
    }.instrument(span).await
}

/// Returns remaining lane capacity after subtracting currently active tasks.
#[must_use]
pub fn available_lane_capacity(limit: usize, active: u64) -> usize {
    let active = usize::try_from(active).unwrap_or(usize::MAX);
    limit.saturating_sub(active)
}

/// Converts a lane limit into the `u64` shape used by database query limits.
#[must_use]
pub fn claim_limit_to_u64(limit: usize) -> u64 {
    u64::try_from(limit).unwrap_or(u64::MAX)
}

/// Aggregate counters returned by a background task dispatch pass.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DispatchStats {
    /// Number of acknowledged user cancellations.
    pub canceled: usize,
    /// Number of tasks claimed for execution.
    pub claimed: usize,
    /// Number of tasks completed successfully.
    pub succeeded: usize,
    /// Number of tasks scheduled for retry.
    pub retried: usize,
    /// Number of tasks permanently failed.
    pub failed: usize,
}

impl DispatchStats {
    /// Adds another dispatch counter set into this one.
    pub fn add(&mut self, other: Self) {
        self.claimed = self.claimed.saturating_add(other.claimed);
        self.succeeded = self.succeeded.saturating_add(other.succeeded);
        self.retried = self.retried.saturating_add(other.retried);
        self.failed = self.failed.saturating_add(other.failed);
        self.canceled = self.canceled.saturating_add(other.canceled);
    }

    /// Returns whether any dispatch activity happened.
    #[must_use]
    pub const fn has_activity(&self) -> bool {
        self.claimed > 0
            || self.succeeded > 0
            || self.retried > 0
            || self.failed > 0
            || self.canceled > 0
    }

    /// Adds a task execution outcome to the aggregate counters.
    pub fn add_outcome(&mut self, outcome: TaskDispatchOutcome) {
        self.succeeded = self.succeeded.saturating_add(outcome.succeeded);
        self.retried = self.retried.saturating_add(outcome.retried);
        self.failed = self.failed.saturating_add(outcome.failed);
        self.canceled = self.canceled.saturating_add(outcome.canceled);
    }
}

/// Counters returned by one claimed task execution.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TaskDispatchOutcome {
    /// Number of acknowledged user cancellations.
    pub canceled: usize,
    /// Number of tasks completed successfully.
    pub succeeded: usize,
    /// Number of tasks scheduled for retry.
    pub retried: usize,
    /// Number of tasks permanently failed.
    pub failed: usize,
}

impl TaskDispatchOutcome {
    /// Creates an acknowledged cancellation outcome.
    #[must_use]
    pub const fn canceled() -> Self {
        Self {
            succeeded: 0,
            retried: 0,
            failed: 0,
            canceled: 1,
        }
    }

    /// Creates a successful task outcome.
    #[must_use]
    pub const fn succeeded() -> Self {
        Self {
            succeeded: 1,
            retried: 0,
            canceled: 0,
            failed: 0,
        }
    }

    /// Creates a retried task outcome.
    #[must_use]
    pub const fn retried() -> Self {
        Self {
            succeeded: 0,
            retried: 1,
            canceled: 0,
            failed: 0,
        }
    }

    /// Creates a permanently failed task outcome.
    #[must_use]
    pub const fn failed() -> Self {
        Self {
            succeeded: 0,
            retried: 0,
            canceled: 0,
            failed: 1,
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
mod pass;
#[cfg(feature = "test-support")]
pub use pass::drain_dispatcher;
#[cfg(any(test, feature = "test-support"))]
pub(crate) use pass::run_claimed_task_batch;

#[cfg(test)]
mod tests;
