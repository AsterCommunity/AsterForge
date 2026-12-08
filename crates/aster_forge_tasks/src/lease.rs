//! Processing lease guards for background task workers.
//!
//! A processing lease protects persisted task state from stale workers. Product crates still own
//! the database columns and compare-and-swap updates, but Forge owns the in-memory guard used by
//! task code and heartbeat loops to decide whether the current worker may keep writing progress.

use std::num::NonZeroU32;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use aster_forge_logging::FailureEdge;
use aster_forge_utils::time::LATEST_STORABLE;
use chrono::{DateTime, TimeDelta, Utc};
use tokio::time::Instant;

use tokio_util::sync::CancellationToken;

use crate::{Result, TaskCoreError};

/// Persisted processing lease assigned when a task is claimed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskLease {
    /// Persisted task identifier.
    pub task_id: i64,
    /// Processing token assigned by the successful claim.
    pub processing_token: i64,
}

impl TaskLease {
    /// Creates a task processing lease.
    #[must_use]
    pub const fn new(task_id: i64, processing_token: i64) -> Self {
        Self {
            task_id,
            processing_token,
        }
    }
}

/// Shared in-memory lease guard observed by task code and heartbeat code.
#[derive(Debug, Clone)]
pub struct TaskLeaseGuard {
    lease: TaskLease,
    renewal_timeout: Duration,
    shutdown_token: Option<CancellationToken>,
    state: Arc<Mutex<TaskLeaseGuardState>>,
    control_stop: CancellationToken,
    /// The heartbeat's failure run for this lease (#294 P3).
    heartbeat_failures: Arc<FailureEdge>,
}

#[derive(Debug)]
struct TaskLeaseGuardState {
    last_renewed_at: Instant,
    termination: Option<TaskLeaseTermination>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TaskLeaseTermination {
    Lost,
    RenewalTimedOut,
    ShutdownRequested,
    CancellationRequested,
}

impl TaskLeaseGuard {
    /// Creates a guard with the provided renewal timeout.
    #[must_use]
    pub fn new(lease: TaskLease, renewal_timeout: Duration) -> Self {
        Self {
            lease,
            renewal_timeout,
            shutdown_token: None,
            control_stop: CancellationToken::new(),
            heartbeat_failures: Arc::default(),
            state: Arc::new(Mutex::new(TaskLeaseGuardState {
                last_renewed_at: Instant::now(),
                termination: None,
            })),
        }
    }

    /// Creates a guard that also observes worker shutdown.
    #[must_use]
    pub fn with_shutdown_token(
        lease: TaskLease,
        renewal_timeout: Duration,
        shutdown_token: CancellationToken,
    ) -> Self {
        Self {
            shutdown_token: Some(shutdown_token),
            ..Self::new(lease, renewal_timeout)
        }
    }

    /// Returns the persisted lease represented by this guard.
    #[must_use]
    pub const fn lease(&self) -> TaskLease {
        self.lease
    }

    /// Records a successful persistent lease renewal.
    pub fn record_renewed(&self) {
        let mut state = self.lock_state();
        if state.termination.is_none() {
            state.last_renewed_at = Instant::now();
        }
    }

    /// Marks the lease as lost and returns the corresponding error.
    #[must_use]
    pub fn mark_lost(&self) -> TaskCoreError {
        let mut state = self.lock_state();
        state.termination = Some(TaskLeaseTermination::Lost);
        self.control_stop.cancel();
        task_lease_lost(self.lease)
    }

    /// Stops product checkpoints after a persisted cancellation request is observed.
    #[must_use]
    pub fn mark_cancel_requested(&self) -> TaskCoreError {
        self.lock_state().termination = Some(TaskLeaseTermination::CancellationRequested);
        self.control_stop.cancel();
        TaskCoreError::CancellationRequested {
            task_id: self.lease.task_id,
            processing_token: self.lease.processing_token,
        }
    }

    /// Marks worker shutdown and returns the corresponding error.
    #[must_use]
    pub fn mark_shutdown_requested(&self) -> TaskCoreError {
        let mut state = self.lock_state();
        state.termination = Some(TaskLeaseTermination::ShutdownRequested);
        self.control_stop.cancel();
        task_worker_shutdown_requested(self.lease)
    }

    /// Returns success only while the lease is still safe for writes.
    ///
    /// # Errors
    ///
    /// Returns [`TaskCoreError`] when the lease has been lost or cancellation was requested.
    pub fn ensure_active(&self) -> Result<()> {
        let mut state = self.lock_state();
        match state.termination {
            Some(TaskLeaseTermination::Lost) => return Err(task_lease_lost(self.lease)),
            Some(TaskLeaseTermination::RenewalTimedOut) => {
                return Err(task_lease_renewal_timed_out(self.lease));
            }
            Some(TaskLeaseTermination::ShutdownRequested) => {
                return Err(task_worker_shutdown_requested(self.lease));
            }
            Some(TaskLeaseTermination::CancellationRequested) => {
                return Err(TaskCoreError::CancellationRequested {
                    task_id: self.lease.task_id,
                    processing_token: self.lease.processing_token,
                });
            }
            None => {}
        }
        if self
            .shutdown_token
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            state.termination = Some(TaskLeaseTermination::ShutdownRequested);
            self.control_stop.cancel();
            return Err(task_worker_shutdown_requested(self.lease));
        }
        if state.last_renewed_at.elapsed() >= self.renewal_timeout {
            state.termination = Some(TaskLeaseTermination::RenewalTimedOut);
            self.control_stop.cancel();
            return Err(task_lease_renewal_timed_out(self.lease));
        }
        Ok(())
    }

    /// Returns the time remaining before an unrenewed lease becomes unsafe.
    #[must_use]
    pub fn remaining_renewal_budget(&self) -> Duration {
        let state = self.lock_state();
        self.renewal_timeout
            .saturating_sub(state.last_renewed_at.elapsed())
    }

    /// The heartbeat's failure run for this lease, shared by every clone of the guard.
    pub(crate) fn heartbeat_failures(&self) -> &FailureEdge {
        &self.heartbeat_failures
    }

    fn lock_state(&self) -> MutexGuard<'_, TaskLeaseGuardState> {
        match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

/// Task execution context passed to product task implementations.
#[derive(Debug, Clone)]
pub struct TaskExecutionContext {
    lease_guard: TaskLeaseGuard,
    shutdown_token: CancellationToken,
}

impl TaskExecutionContext {
    /// Creates a task execution context.
    #[must_use]
    pub fn new(
        lease: TaskLease,
        renewal_timeout: Duration,
        shutdown_token: CancellationToken,
    ) -> Self {
        Self {
            lease_guard: TaskLeaseGuard::with_shutdown_token(
                lease,
                renewal_timeout,
                shutdown_token.clone(),
            ),
            shutdown_token,
        }
    }

    /// Returns the lease guard used by progress and heartbeat updates.
    #[must_use]
    pub const fn lease_guard(&self) -> &TaskLeaseGuard {
        &self.lease_guard
    }

    /// Returns success only while the worker should continue task execution.
    ///
    /// # Errors
    ///
    /// Returns [`TaskCoreError`] when the lease has been lost or shutdown was requested.
    pub fn ensure_active(&self) -> Result<()> {
        self.lease_guard.ensure_active()
    }

    /// Sleeps until `duration` elapses or execution becomes unsafe.
    ///
    /// # Errors
    ///
    /// Returns [`TaskCoreError`] on shutdown, user cancellation, lease loss or renewal timeout.
    pub async fn sleep_or_shutdown(&self, duration: Duration) -> Result<()> {
        self.lease_guard.ensure_active()?;
        tokio::select! {
            biased;
            stopped = self.stop_requested() => stopped,
            () = tokio::time::sleep(duration) => self.lease_guard.ensure_active(),
        }
    }

    /// Waits until execution must stop, including when heartbeat storage remains pending.
    ///
    /// # Errors
    ///
    /// Returns [`TaskCoreError`] on shutdown, user cancellation, lease loss or renewal timeout.
    pub async fn stop_requested(&self) -> Result<()> {
        loop {
            self.lease_guard.ensure_active()?;
            let renewal_budget = self.lease_guard.remaining_renewal_budget();
            tokio::select! {
                biased;
                ()=self.shutdown_token.cancelled()=>return self.lease_guard.ensure_active(),
                ()=self.lease_guard.control_stop.cancelled()=>return self.lease_guard.ensure_active(),
                ()=tokio::time::sleep(renewal_budget)=> {
                    self.lease_guard.ensure_active()?;
                }
            }
        }
    }
}

/// Creates the error used when a worker loses its persisted lease.
pub const fn task_lease_lost(lease: TaskLease) -> TaskCoreError {
    TaskCoreError::LeaseLost {
        task_id: lease.task_id,
        processing_token: lease.processing_token,
    }
}

/// Creates the error used when a worker exceeds its renewal timeout.
pub const fn task_lease_renewal_timed_out(lease: TaskLease) -> TaskCoreError {
    TaskCoreError::LeaseRenewalTimedOut {
        task_id: lease.task_id,
        processing_token: lease.processing_token,
    }
}

/// Creates the error used when a worker observes cooperative shutdown.
pub const fn task_worker_shutdown_requested(lease: TaskLease) -> TaskCoreError {
    TaskCoreError::WorkerShutdownRequested {
        task_id: lease.task_id,
        processing_token: lease.processing_token,
    }
}

/// How long a claimed task's processing lease lasts: the lifetime a claim or heartbeat writes
/// (`expires_at`), the staleness after which another worker may reclaim the task
/// (`stale_before`), and, with the heartbeat interval, the in-memory renewal deadline.
///
/// It is a duration, never a time: Forge hands it to the product's claim and heartbeat stores,
/// which read their own `aster_forge_db::clock::Clock` after their locks and date the lease from
/// that reading (#404). Whole seconds, at least one, so no lease is born expired. A constant
/// lease is [`Self::secs`], checked at compile time:
///
/// ```
/// use aster_forge_tasks::LeaseTtl;
/// const LEASE: LeaseTtl = LeaseTtl::secs::<300>();
/// assert_eq!(LEASE.as_duration().as_secs(), 300);
/// ```
///
/// A lease known only at run time (a setting) is [`Self::from_secs`] with a `NonZeroU32`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LeaseTtl(NonZeroU32);

impl LeaseTtl {
    /// A lease of `N` whole seconds, for a constant: a zero lease does not compile (#435).
    ///
    /// ```compile_fail,E0080
    /// const NONE: aster_forge_tasks::LeaseTtl = aster_forge_tasks::LeaseTtl::secs::<0>();
    /// ```
    #[must_use]
    pub const fn secs<const N: u32>() -> Self {
        const { assert!(N > 0, "a task lease lasts at least one second") };
        // `N - 1` cannot underflow: the assertion above refuses `N == 0` at compile time.
        Self(NonZeroU32::MIN.saturating_add(N - 1))
    }

    /// A lease of `secs` whole seconds, for a value known only at run time (a deserialized
    /// `NonZeroU32` setting); a constant lease is [`Self::secs`].
    #[must_use]
    pub const fn from_secs(secs: NonZeroU32) -> Self {
        Self(secs)
    }

    /// The lease length.
    #[must_use]
    pub fn as_duration(self) -> Duration {
        Duration::from_secs(u64::from(self.0.get()))
    }

    fn delta(self) -> TimeDelta {
        TimeDelta::seconds(i64::from(self.0.get()))
    }

    /// The expiry a claim or heartbeat at `now` writes: `now` plus the lease, capped at
    /// [`LATEST_STORABLE`] so every backend stores it.
    #[must_use]
    pub fn expires_at(self, now: DateTime<Utc>) -> DateTime<Utc> {
        now.checked_add_signed(self.delta())
            .unwrap_or(LATEST_STORABLE)
            .min(LATEST_STORABLE)
    }

    /// The heartbeat time before which a processing task counts as abandoned at `now`, and may be
    /// reclaimed: `now` minus the lease, saturated at the earliest time chrono represents.
    #[must_use]
    pub fn stale_before(self, now: DateTime<Utc>) -> DateTime<Utc> {
        now.checked_sub_signed(self.delta())
            .unwrap_or(DateTime::<Utc>::MIN_UTC)
    }

    /// The in-memory renewal timeout that stops a worker whose heartbeats stopped landing: the
    /// lease minus one heartbeat interval (at least one second), so the worker gives up before
    /// another one can reclaim the task.
    #[must_use]
    pub fn renewal_timeout(self, heartbeat_interval: Duration) -> Duration {
        self.as_duration()
            .saturating_sub(heartbeat_interval.max(Duration::from_secs(1)))
            .max(Duration::from_secs(1))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use chrono::Utc;
    use std::sync::{Arc, Barrier};
    use tokio_util::sync::CancellationToken;

    use super::{LeaseTtl, TaskExecutionContext, TaskLease, TaskLeaseGuard};

    #[test]
    fn lease_guard_reports_lost_lease_after_mark_lost() {
        let guard = TaskLeaseGuard::new(TaskLease::new(7, 2), Duration::from_mins(1));

        let error = guard.mark_lost();

        assert!(error.is_task_lease_lost());
        assert!(
            guard
                .ensure_active()
                .is_err_and(|error| error.is_task_lease_lost())
        );
    }

    #[test]
    fn lease_guard_reports_renewal_timeout() {
        let guard = TaskLeaseGuard::new(TaskLease::new(7, 2), Duration::ZERO);

        let error = guard.ensure_active().expect_err("lease should time out");

        assert!(error.is_task_lease_renewal_timed_out());
    }

    #[test]
    fn lease_guard_observes_shutdown_token() {
        let shutdown_token = CancellationToken::new();
        let guard = TaskLeaseGuard::with_shutdown_token(
            TaskLease::new(7, 2),
            Duration::from_mins(1),
            shutdown_token.clone(),
        );

        shutdown_token.cancel();

        assert!(
            guard
                .ensure_active()
                .is_err_and(|error| error.is_task_worker_shutdown_requested())
        );
    }

    #[tokio::test]
    async fn execution_context_sleep_returns_on_shutdown() {
        let shutdown_token = CancellationToken::new();
        let context = TaskExecutionContext::new(
            TaskLease::new(7, 2),
            Duration::from_mins(1),
            shutdown_token.clone(),
        );

        shutdown_token.cancel();
        let error = context
            .sleep_or_shutdown(Duration::from_mins(1))
            .await
            .expect_err("sleep should stop for shutdown");

        assert!(error.is_task_worker_shutdown_requested());
    }

    #[test]
    fn lease_timing_matches_yggdrasil_and_drive_policy() {
        let now = chrono::DateTime::<Utc>::from_timestamp(1_800_000_000, 0).expect("a valid time");
        let minute = LeaseTtl::secs::<60>();

        assert_eq!(minute.expires_at(now), now + chrono::Duration::seconds(60));
        assert_eq!(
            minute.stale_before(now),
            now - chrono::Duration::seconds(60)
        );
        assert_eq!(
            minute.renewal_timeout(Duration::from_secs(10)),
            Duration::from_secs(50)
        );
        let second = LeaseTtl::secs::<1>();
        assert_eq!(
            second.renewal_timeout(Duration::from_secs(10)),
            Duration::from_secs(1)
        );
    }

    /// The compile-time constructor builds the same lease as the run-time one, at both ends of
    /// the range (#435).
    #[test]
    fn a_constant_lease_equals_the_run_time_one() {
        const MINUTE: LeaseTtl = LeaseTtl::secs::<60>();
        assert_eq!(MINUTE.as_duration(), Duration::from_secs(60));
        assert_eq!(
            LeaseTtl::secs::<1>(),
            LeaseTtl::from_secs(std::num::NonZeroU32::MIN)
        );
        assert_eq!(
            LeaseTtl::secs::<{ u32::MAX }>(),
            LeaseTtl::from_secs(std::num::NonZeroU32::MAX)
        );
    }

    #[test]
    fn lease_times_saturate_inside_the_stored_range() {
        let longest = LeaseTtl::from_secs(std::num::NonZeroU32::MAX);
        assert_eq!(
            longest.expires_at(aster_forge_utils::time::LATEST_STORABLE),
            aster_forge_utils::time::LATEST_STORABLE
        );
        assert_eq!(
            longest.stale_before(chrono::DateTime::<Utc>::MIN_UTC),
            chrono::DateTime::<Utc>::MIN_UTC
        );
    }
    #[tokio::test]
    async fn user_cancellation_interrupts_sleep_and_pending_io_waits() {
        let context = super::TaskExecutionContext::new(
            TaskLease::new(1, 1),
            Duration::from_mins(1),
            CancellationToken::new(),
        );
        let sleeping = context.clone();
        let waiting = context.clone();
        let sleep =
            tokio::spawn(async move { sleeping.sleep_or_shutdown(Duration::from_hours(1)).await });
        let io = tokio::spawn(async move { waiting.stop_requested().await });
        let _ = context.lease_guard().mark_cancel_requested();
        assert!(
            tokio::time::timeout(Duration::from_secs(1), sleep)
                .await
                .unwrap()
                .unwrap()
                .unwrap_err()
                .is_task_cancellation_requested()
        );
        assert!(
            tokio::time::timeout(Duration::from_secs(1), io)
                .await
                .unwrap()
                .unwrap()
                .unwrap_err()
                .is_task_cancellation_requested()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn renewal_timeout_interrupts_sleep_and_pending_io_waits() {
        let context = super::TaskExecutionContext::new(
            TaskLease::new(2, 1),
            Duration::from_millis(20),
            CancellationToken::new(),
        );
        let sleeping = context.clone();
        let waiting = context.clone();
        let sleep =
            tokio::spawn(async move { sleeping.sleep_or_shutdown(Duration::from_secs(1)).await });
        let io = tokio::spawn(async move { waiting.stop_requested().await });
        let sleep_error = tokio::time::timeout(Duration::from_secs(1), sleep)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        let io_error = tokio::time::timeout(Duration::from_secs(1), io)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert!(sleep_error.is_task_lease_renewal_timed_out());
        assert!(io_error.is_task_lease_renewal_timed_out());
    }

    #[tokio::test(start_paused = true)]
    async fn renewal_wait_timer_restarts_after_a_concurrent_heartbeat() {
        let context = super::TaskExecutionContext::new(
            TaskLease::new(3, 2),
            Duration::from_millis(80),
            CancellationToken::new(),
        );
        let waiting = context.clone();
        let io = tokio::spawn(async move { waiting.stop_requested().await });
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        context.lease_guard().record_renewed();
        tokio::time::sleep(Duration::from_millis(50)).await;
        tokio::task::yield_now().await;
        assert!(
            !io.is_finished(),
            "renewal must keep the original I/O wait alive"
        );
        let error = tokio::time::timeout(Duration::from_secs(1), io)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert!(error.is_task_lease_renewal_timed_out());
    }

    #[tokio::test]
    async fn poisoned_lease_state_lock_recovers_and_clears_pending_io() {
        let context = super::TaskExecutionContext::new(
            TaskLease::new(4, 2),
            Duration::from_secs(1),
            CancellationToken::new(),
        );
        let guard = context.lease_guard().clone();
        let failed = Arc::new(Barrier::new(2));
        let thread_failed = failed.clone();
        let lock = guard.state.clone();
        let thread = std::thread::spawn(move || {
            let _ = std::panic::catch_unwind(|| {
                let _state = lock.lock().unwrap();
                thread_failed.wait();
                panic!("poison the lease state lock");
            });
        });
        failed.wait();
        thread.join().unwrap();
        assert!(guard.ensure_active().is_ok());
        let error = guard.mark_lost();
        assert!(error.is_task_lease_lost());
        assert!(
            context
                .stop_requested()
                .await
                .unwrap_err()
                .is_task_lease_lost()
        );
    }
    #[tokio::test(start_paused = true)]
    async fn renewed_lease_preserves_original_sleep_deadline_and_explicit_stop_wakes_io() {
        let context = TaskExecutionContext::new(
            TaskLease::new(5, 2),
            Duration::from_millis(80),
            CancellationToken::new(),
        );
        let sleeping = context.clone();
        let waiting = context.clone();
        let started = tokio::time::Instant::now();
        let sleep =
            tokio::spawn(
                async move { sleeping.sleep_or_shutdown(Duration::from_millis(110)).await },
            );
        let io = tokio::spawn(async move { waiting.stop_requested().await });
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        context.lease_guard().record_renewed();
        assert!(sleep.await.unwrap().is_ok());
        assert_eq!(started.elapsed(), Duration::from_millis(110));
        assert!(!io.is_finished());
        assert!(
            context
                .lease_guard()
                .mark_shutdown_requested()
                .is_task_worker_shutdown_requested()
        );
        assert!(
            io.await
                .unwrap()
                .unwrap_err()
                .is_task_worker_shutdown_requested()
        );
    }
    #[tokio::test(start_paused = true)]
    async fn pending_heartbeat_rpc_cannot_keep_an_expired_handler_alive() {
        struct PendingStore {
            entered: std::sync::Arc<tokio::sync::Notify>,
            dropped: CancellationToken,
        }
        #[async_trait::async_trait]
        impl crate::TaskHeartbeatStore for PendingStore {
            type Error = crate::TaskCoreError;
            async fn touch_task_heartbeat(
                &self,
                _lease: TaskLease,
                _lease_ttl: LeaseTtl,
            ) -> crate::Result<crate::TaskHeartbeatOutcome> {
                let _rpc_dropped = self.dropped.clone().drop_guard();
                self.entered.notify_one();
                std::future::pending().await
            }
        }
        let context = TaskExecutionContext::new(
            TaskLease::new(6, 2),
            Duration::from_millis(50),
            CancellationToken::new(),
        );
        let entered = std::sync::Arc::new(tokio::sync::Notify::new());
        let dropped = CancellationToken::new();
        let stop = CancellationToken::new();
        let handle = crate::spawn_task_heartbeat_with_interval(
            PendingStore {
                entered: entered.clone(),
                dropped: dropped.clone(),
            },
            context.lease_guard().clone(),
            stop.clone(),
            Duration::from_millis(10),
            LeaseTtl::secs::<60>(),
        );
        entered.notified().await;
        let error = tokio::time::timeout(Duration::from_secs(1), context.stop_requested())
            .await
            .unwrap()
            .unwrap_err();
        assert!(error.is_task_lease_renewal_timed_out());
        assert!(
            !dropped.is_cancelled(),
            "the heartbeat store is still pending when the handler stops"
        );
        crate::stop_task_heartbeat(stop, handle).await;
        assert!(
            dropped.is_cancelled(),
            "shutdown joins and drops the pending heartbeat RPC"
        );
    }
}
