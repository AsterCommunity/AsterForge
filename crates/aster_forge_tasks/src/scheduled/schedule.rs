//! Scheduled runtime task catalog and runner primitives.

// The runner and its claims run only in the leased group, over the database store (#640); the
// unit tests drive them over doubles.
#[cfg(any(feature = "store", test))]
mod claim;
#[cfg(feature = "store")]
mod leased;
#[cfg(any(feature = "store", test))]
mod run;

#[cfg(feature = "store")]
pub use leased::{LeasedScheduledRuntimeConfig, ScheduledRuntimeTaskGroup};
#[cfg(any(feature = "store", test))]
pub(crate) use run::{ScheduledPeriodicTask, run_scheduled_periodic_task};

use std::time::Duration;

#[cfg(any(feature = "store", test))]
use aster_forge_db::clock::Clock;
#[cfg(any(feature = "store", test))]
use aster_forge_runtime::FencedWrite;
#[cfg(any(feature = "store", test))]
use aster_forge_utils::id::RuntimeId;
#[cfg(any(feature = "store", test))]
use chrono::{DateTime, Utc};

use crate::ScheduledTaskName;
#[cfg(any(feature = "store", test))]
use crate::{ScheduledRunOutcome, ScheduledTaskKey};

/// One scheduled task a group runs: its name and display name in the catalog, how often it runs,
/// and its body.
///
/// The body and the interval are closures that capture what they need (the product's state, or
/// a Forge domain's stores and the configuration key it reads), so a Forge domain builds its
/// upkeep as a `ScheduledTask` of its own and the product registers it like one of its own tasks:
///
/// ```
/// use std::time::Duration;
///
/// use aster_forge_tasks::{ScheduledRunOutcome, ScheduledTask, ScheduledTaskName};
///
/// const TRASH_CLEANUP: ScheduledTaskName = ScheduledTaskName::new("trash-cleanup");
///
/// let task = ScheduledTask {
///     name: TRASH_CLEANUP,
///     display_name: "Trash cleanup",
///     interval: || Duration::from_hours(1),
///     jitter_cap: Some(Duration::from_secs(30)),
///     run: || async { ScheduledRunOutcome::Idle },
/// };
/// # let _ = task;
/// ```
pub struct ScheduledTask<Interval, Run> {
    /// The task's name: the catalog key is the group's namespace and this name.
    pub name: ScheduledTaskName,
    /// The operator-facing name, stored in the catalog for the product's admin pages.
    pub display_name: &'static str,
    /// The interval, read after every run (a configuration value the operator may change).
    pub interval: Interval,
    /// An upper bound for the positive jitter added to each wait (at most a tenth of the
    /// interval), or `None`.
    pub jitter_cap: Option<Duration>,
    /// The body: what one run did. A panic is recorded as
    /// `Failed { code: "panic", .. }` with Forge's own text, never the payload.
    pub run: Run,
}

#[cfg(any(feature = "store", test))]
/// One scheduled runtime task entry registered by a product runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScheduledTaskCatalogEntry<'a> {
    /// The task's namespace and name.
    pub key: &'a ScheduledTaskKey,
    /// Operator-facing display name.
    pub display_name: &'a str,
}

#[cfg(any(feature = "store", test))]
/// Whether an ensure added the task to the catalog.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScheduledTaskEnsured {
    /// The catalog did not hold the task; it does now, due at once.
    Added,
    /// The catalog held the task already; its schedule is unchanged.
    Present,
}

#[cfg(any(feature = "store", test))]
/// Request to atomically claim one due scheduled task firing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScheduledTaskClaimRequest<'a> {
    /// The task to claim.
    pub key: &'a ScheduledTaskKey,
    /// The claiming process's runtime id.
    pub owner_id: &'a RuntimeId,
    /// Claim TTL, from the store's reading when it claims. Another runtime may reclaim after
    /// this duration.
    pub claim_ttl: Duration,
}

#[cfg(any(feature = "store", test))]
/// Claimed scheduled task firing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduledTaskClaim {
    /// The claimed task.
    pub key: ScheduledTaskKey,
    /// The runtime id of the process that owns this claim.
    pub owner_id: RuntimeId,
    /// Due timestamp that was claimed.
    pub scheduled_at: DateTime<Utc>,
    /// Claim acquisition timestamp.
    pub claimed_at: DateTime<Utc>,
    /// Claim expiry timestamp.
    pub claim_expires_at: DateTime<Utc>,
}

#[cfg(any(feature = "store", test))]
/// Completion update for a claimed scheduled task: its run's outcome and times.
///
/// The store dates the completion with its own reading and sets the next due time to that
/// reading plus [`Self::interval`], so time spent after the body (the store call) never makes
/// the row's times stale.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduledTaskCompletion {
    /// Claimed firing to complete.
    pub claim: ScheduledTaskClaim,
    /// What the run did: the store applies it to the task's run status.
    pub outcome: ScheduledRunOutcome,
    /// When the task body started: its finish less its duration (`Instant`), so a run is dated
    /// by one clock reading.
    pub started_at: DateTime<Utc>,
    /// When the task body finished, by the runner's clock: a measurement. The store keeps it as
    /// the task's last finish, and it dates the run's status and events.
    pub finished_at: DateTime<Utc>,
    /// The task's interval: the next firing is due this long after the store's reading when it
    /// completes this one.
    pub interval: Duration,
}

#[cfg(any(feature = "store", test))]
/// Renewal update for a claim whose task body is still running.
///
/// The store must apply the same ownership predicate as completion (task key,
/// owner id, and claim acquisition timestamp), so a renewal can never revive a
/// claim another runtime has already reclaimed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScheduledTaskClaimRenewal<'a> {
    /// Owned claim to renew.
    pub claim: &'a ScheduledTaskClaim,
    /// Fresh claim TTL, applied from the store's reading when it renews.
    pub claim_ttl: Duration,
}

/// The catalog's claim protocol, which the leased group's runner drives (feature `store`; public
/// only with `test-support`, for tests that drive it step by step). Products never call it: they
/// register `ScheduledTask`s and read `ScheduledTaskDbStore::statuses` and `events`.
///
/// The store reads the current time from its own clock when it serves a call, and derives every
/// time it writes from that reading; only a completion carries times, the runner's measured
/// [`ScheduledTaskCompletion::started_at`] and [`ScheduledTaskCompletion::finished_at`].
///
/// The runner ensures the task's catalog row, atomically claims each due firing, runs the body
/// once (a panic is a failure) and completes the firing with its outcome, which advances the next
/// due timestamp. The database implementation is `ScheduledTaskDbStore`; the unit tests use
/// in-memory doubles.
///
/// # Time
///
/// The store dates catalog rows, claims and completions from its own clock
/// (`ScheduledTaskDbStore`: the clock set on its `ForgeReady`), and computes a completed task's
/// next due time from its reading plus the task's interval. The runner reads that same clock,
/// through [`ScheduledTaskStore::clock`], only for what it measures itself: when a body finished,
/// which the completion stores as the last finish and dates the run's status and events with.
/// One handle serves both by construction (#404).
#[cfg(any(feature = "store", test))]
#[async_trait::async_trait]
pub trait ScheduledTaskStore: Clone + Send + Sync + 'static {
    /// Store error type.
    type Error: std::error::Error + Send + Sync + 'static;

    /// The clock the store dates its rows with (for `ScheduledTaskDbStore`, the one set on its
    /// `ForgeReady`). The runner reads it for a body's finish, so the runner's times and the
    /// store's come from one source.
    fn clock(&self) -> &Clock;

    /// Ensures one scheduled task is present in the catalog, with the entry's display name. A
    /// task the catalog does not hold yet is due at once: its first due time is the store's
    /// reading.
    ///
    /// Returns whether this call added the task. The runner ensures a task when it starts and
    /// after a declined claim, and claims again in the same tick when the task was missing.
    ///
    /// # Errors
    ///
    /// The store's error: for `ScheduledTaskDbStore`, an invalid entry, a clock reading or a
    /// database failure.
    async fn ensure_scheduled_task(
        &self,
        entry: ScheduledTaskCatalogEntry<'_>,
    ) -> std::result::Result<ScheduledTaskEnsured, Self::Error>;

    /// Attempts to claim one due scheduled task firing. `None` when the task is not due, another
    /// runtime holds a fresh claim, or the catalog does not hold the task.
    ///
    /// # Errors
    ///
    /// The store's error: for `ScheduledTaskDbStore`, an invalid request, a clock reading or a
    /// database failure.
    async fn claim_scheduled_task(
        &self,
        request: ScheduledTaskClaimRequest<'_>,
    ) -> std::result::Result<Option<ScheduledTaskClaim>, Self::Error>;

    /// Renews an owned claim while the task body is still running.
    ///
    /// [`FencedWrite::Fenced`] means the ownership predicate did not match, so
    /// the worker must treat the claim as lost and stop renewing. Returning
    /// `Err(_)` is treated as transient and retried on the next renewal tick.
    ///
    /// # Errors
    ///
    /// The store's error: for `ScheduledTaskDbStore`, an invalid renewal, a clock reading or a
    /// database failure.
    async fn renew_scheduled_task_claim(
        &self,
        renewal: ScheduledTaskClaimRenewal<'_>,
    ) -> std::result::Result<FencedWrite, Self::Error>;

    /// Releases an owned claim whose task body never started, keeping the
    /// due timestamp so another runtime can claim the same firing at once.
    ///
    /// The store must apply the completion ownership predicate (task key,
    /// owner id and claim acquisition timestamp) so a claim another runtime
    /// has taken over is never cleared ([`FencedWrite::Fenced`]).
    ///
    /// # Errors
    ///
    /// The store's error: for `ScheduledTaskDbStore`, a clock reading or a database failure.
    async fn release_scheduled_task_claim(
        &self,
        claim: &ScheduledTaskClaim,
    ) -> std::result::Result<FencedWrite, Self::Error>;

    /// Completes a claimed firing with its run's outcome: applies it to the task's run status,
    /// writes the status and its events, and advances the next due timestamp to the store's
    /// reading plus the completion's interval, all under the claim's fence.
    /// `ScheduledTaskDbStore` does it in one transaction that holds the task's row lock, reads
    /// its clock after the lock, and runs again after a deadlock or serialization failure; a
    /// claim that moved on ([`FencedWrite::Fenced`]) writes nothing.
    ///
    /// # Errors
    ///
    /// The store's error: for `ScheduledTaskDbStore`, a next due time that overflows or does
    /// not pass the claimed one, a clock reading or a database failure; nothing is written then.
    async fn complete_scheduled_task(
        &self,
        completion: ScheduledTaskCompletion,
    ) -> std::result::Result<FencedWrite, Self::Error>;
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod logging_tests;
