//! Shared dispatcher mechanics and result counters.

use aster_forge_logging::Instrument;
use std::future::Future;
use std::time::Duration;

use aster_forge_utils::numbers::duration_to_u64_millis_saturating;
use aster_forge_utils::time::Clock;
use chrono::{DateTime, Utc};
use futures::stream::{self, StreamExt};

use crate::{TaskCoreError, TaskLease, TaskRecord, task_lease_expires_at};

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
#[derive(Debug, Clone, Copy)]
pub struct TaskClaimRequest<Kind: 'static, Lane> {
    /// Lane configuration whose quota decides how many rows this lane may claim.
    pub lane: TaskLaneConfig<Kind, Lane>,
    /// Upper bound on tasks claimed in this single atomic acquisition.
    pub max_claim: usize,
    /// Instant used for all token and expiry arithmetic.
    pub now: DateTime<Utc>,
    /// Tasks whose persisted heartbeat predates this instant are eligible for reclaim.
    pub stale_before: DateTime<Utc>,
    /// Expiry assigned to newly claimed leases; consumers must renew before it elapses.
    pub lease_expires_at: DateTime<Utc>,
    processing_stale_secs: i64,
}

impl<Kind: Copy, Lane: Copy> TaskClaimRequest<Kind, Lane> {
    /// Refreshes timing after waiting for an authoritative quota lock.
    #[must_use]
    pub fn at(mut self, now: DateTime<Utc>) -> Self {
        self.now = now;
        self.stale_before = now
            .checked_sub_signed(
                chrono::Duration::try_seconds(self.processing_stale_secs.max(1))
                    .unwrap_or(chrono::Duration::MAX),
            )
            .unwrap_or(DateTime::<Utc>::MIN_UTC);
        self.lease_expires_at = task_lease_expires_at(now, self.processing_stale_secs);
        self
    }
}

/// Product storage adapter for an atomic, capacity-bounded claim. Products own ORM rows, SQL and
/// shared quota authority; Forge owns request timing, token arithmetic and result validation.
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

/// Claims due tasks while keeping selection and fenced updates inside the product store. The
/// request's timing comes from `clock` (the product's); a store that waits for a quota lock
/// re-times it with [`TaskClaimRequest::at`].
/// # Errors
/// Returns storage errors or rejects an invalid/duplicate/over-capacity store result.
pub async fn claim_due_for_lane<Store, Task, Kind, Lane, LaneFn>(
    store: &Store,
    lane_config: TaskLaneConfig<Kind, Lane>,
    available_slots: usize,
    processing_stale_secs: i64,
    task_lane: LaneFn,
    clock: &dyn Clock,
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
        let now = clock.now();
        let request = TaskClaimRequest {
            lane: lane_config,
            max_claim,
            now,
            stale_before: now,
            lease_expires_at: now,
            processing_stale_secs,
        }
        .at(now);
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

/// Runs item handlers with a bounded number of in-flight futures.
///
/// Claimed task batches are already capacity-checked by lane claiming. This helper only preserves
/// the product's requested upper bound while letting independent task futures finish out of order.
pub async fn run_with_concurrency_limit<T, O, F, Fut>(
    items: Vec<T>,
    limit: usize,
    handler: F,
) -> Vec<O>
where
    F: FnMut(T) -> Fut,
    Fut: Future<Output = O>,
{
    stream::iter(items.into_iter().map(handler))
        .buffer_unordered(limit.max(1))
        .collect()
        .await
}

/// Runs lane dispatchers concurrently and aggregates lane statistics.
///
/// If one or more lanes fail, the first error is returned after all lanes have completed. This
/// mirrors the existing Yggdrasil and Drive behavior: independent lanes are allowed to finish, then
/// the dispatch pass reports the first lane failure to the caller.
///
/// # Errors
///
/// Returns the dispatcher error from the first lane that does not complete successfully.
pub async fn dispatch_lanes<Kind, Lane, Error, F, Fut>(
    lane_configs: Vec<TaskLaneConfig<Kind, Lane>>,
    lane_parallelism: usize,
    dispatch_lane: F,
) -> std::result::Result<DispatchStats, Error>
where
    Kind: Send + Sync + 'static,
    Lane: Send + Sync,
    F: FnMut(TaskLaneConfig<Kind, Lane>) -> Fut,
    Fut: Future<Output = std::result::Result<DispatchStats, Error>>,
{
    let lane_results = stream::iter(lane_configs.into_iter().map(dispatch_lane))
        .buffer_unordered(lane_parallelism.max(1))
        .collect::<Vec<_>>()
        .await;
    let mut stats = DispatchStats::default();
    let mut first_error = None;

    for result in lane_results {
        match result {
            Ok(lane_stats) => stats.add(lane_stats),
            Err(error) => {
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
    }

    if let Some(first_error) = first_error {
        return Err(first_error);
    }

    Ok(stats)
}

/// Runs an already claimed task batch and aggregates task execution outcomes.
///
/// The batch is sorted before execution so products can preserve stable created-at/id ordering
/// while still allowing individual task futures to finish out of order.
///
/// # Errors
///
/// Returns the handler error from a claimed task that does not complete successfully.
pub async fn run_claimed_task_batch<T, SortKey, Error, SortFn, HandlerFn, HandlerFut>(
    mut claimed_tasks: Vec<T>,
    sort_key: SortFn,
    handler: HandlerFn,
) -> std::result::Result<DispatchStats, Error>
where
    SortKey: Ord,
    SortFn: FnMut(&T) -> SortKey,
    HandlerFn: FnMut(T) -> HandlerFut,
    HandlerFut: Future<Output = std::result::Result<TaskDispatchOutcome, Error>>,
{
    let concurrency = claimed_tasks.len().max(1);
    claimed_tasks.sort_by_key(sort_key);

    let results = run_with_concurrency_limit(claimed_tasks, concurrency, handler).await;
    let mut stats = DispatchStats::default();
    let mut first_error = None;

    for result in results {
        match result {
            Ok(outcome) => stats.add_outcome(outcome),
            Err(error) => {
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
    }

    if let Some(first_error) = first_error {
        return Err(first_error);
    }

    Ok(stats)
}

/// Drains a dispatcher until it has no claimed work and no active processing tasks.
///
/// Product crates provide the real dispatch function and processing-count query. The helper keeps
/// the shared bounded retry loop and aggregate statistics in Forge while leaving storage and status
/// semantics outside this crate.
///
/// # Errors
///
/// Returns an error when dispatching or counting remaining work fails.
pub async fn drain_dispatcher<DispatchFn, DispatchFut, CountFn, CountFut, Error>(
    max_rounds: usize,
    processing_poll_interval: Duration,
    mut dispatch_due: DispatchFn,
    mut count_processing: CountFn,
) -> std::result::Result<DispatchStats, Error>
where
    DispatchFn: FnMut() -> DispatchFut,
    DispatchFut: Future<Output = std::result::Result<DispatchStats, Error>>,
    CountFn: FnMut() -> CountFut,
    CountFut: Future<Output = std::result::Result<u64, Error>>,
{
    let mut total = DispatchStats::default();
    aster_forge_logging::trace!("draining background task dispatcher");

    for _ in 0..max_rounds {
        let stats = dispatch_due().await?;
        let claimed = stats.claimed;
        total.add(stats);
        if claimed > 0 {
            continue;
        }

        if count_processing().await? == 0 {
            aster_forge_logging::trace!(
                "background task drain finished because no tasks are processing"
            );
            break;
        }

        tokio::time::sleep(processing_poll_interval).await;
    }

    aster_forge_logging::debug!(
        claimed = total.claimed,
        succeeded = total.succeeded,
        retried = total.retried,
        failed = total.failed,
        "background task dispatcher drain completed"
    );
    Ok(total)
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
        self.claimed += other.claimed;
        self.succeeded += other.succeeded;
        self.retried += other.retried;
        self.failed += other.failed;
        self.canceled += other.canceled;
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
        self.succeeded += outcome.succeeded;
        self.retried += outcome.retried;
        self.failed += outcome.failed;
        self.canceled += outcome.canceled;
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

#[cfg(test)]
mod tests;
