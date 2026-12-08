//! Heartbeat loop for claimed background task leases.
//!
//! Product crates own the persistence update that extends a task lease, and date it from their
//! own `aster_forge_db::clock::Clock` (#404): Forge hands them the lease and its [`LeaseTtl`],
//! never a time. Forge owns the surrounding loop: interval scheduling, cooperative stop handling,
//! stale-worker detection, and transient storage-error handling.

use aster_forge_logging::Instrument;
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;

use crate::{LeaseTtl, TaskCoreError, TaskLease, TaskLeaseGuard};

/// Result of an authoritative lease renewal/control check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskHeartbeatOutcome {
    /// The conditional renewal matched; the lease stays valid in storage.
    Renewed,
    /// The conditional update did not match, so another worker owns the task and this
    /// worker must stop before writing any result.
    Lost,
    /// Storage reports a cancellation request; the worker stops without writing final success.
    CancellationRequested,
}

impl From<bool> for TaskHeartbeatOutcome {
    fn from(renewed: bool) -> Self {
        if renewed { Self::Renewed } else { Self::Lost }
    }
}

/// Product storage adapter used by the generic heartbeat loop.
#[async_trait::async_trait]
pub trait TaskHeartbeatStore: Send + Sync {
    /// Product error type returned by heartbeat storage operations; a failed heartbeat logs it
    /// with its source chain.
    type Error: From<TaskCoreError> + std::error::Error + Send + 'static;

    /// Attempts to persist one heartbeat renewal for the given lease: the store reads its clock
    /// and writes the heartbeat time and `lease_ttl.expires_at(now)` in one fenced update (a
    /// reading made stale by a wait for that row only shortens the lease).
    ///
    /// Returning `Ok(TaskHeartbeatOutcome::Lost)` means the conditional update did not match the current task status or
    /// processing token, so the worker must treat the lease as lost. Returning `Err(_)` is treated
    /// as a transient storage failure unless the in-memory lease guard has already timed out.
    async fn touch_task_heartbeat(
        &self,
        lease: TaskLease,
        lease_ttl: LeaseTtl,
    ) -> std::result::Result<TaskHeartbeatOutcome, Self::Error>;
}

/// Runs heartbeat updates until stopped, the persisted lease is lost, or renewal times out. Each
/// heartbeat renews the lease for `lease_ttl`, dated by the store's own clock.
pub async fn run_task_heartbeat_loop<Store>(
    store: Store,
    lease_guard: TaskLeaseGuard,
    stop_token: CancellationToken,
    interval: std::time::Duration,
    lease_ttl: LeaseTtl,
) where
    Store: TaskHeartbeatStore,
{
    let mut heartbeat = tokio::time::interval(interval);
    heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);
    heartbeat.tick().await;

    loop {
        tokio::select! {
            () = stop_token.cancelled() => return,
            _ = heartbeat.tick() => {
                let result = tokio::select! {
                    () = stop_token.cancelled() => return,
                    result = store.touch_task_heartbeat(lease_guard.lease(), lease_ttl) => result,
                };

                if evaluate_heartbeat_result(&lease_guard, result).is_err() {
                    return;
                }
            }
        }
    }
}

/// Spawns a heartbeat worker with the provided interval, renewing the lease for `lease_ttl`.
pub fn spawn_task_heartbeat_with_interval<Store>(
    store: Store,
    lease_guard: TaskLeaseGuard,
    stop_token: CancellationToken,
    interval: std::time::Duration,
    lease_ttl: LeaseTtl,
) -> JoinHandle<()>
where
    Store: TaskHeartbeatStore + 'static,
{
    tokio::spawn(
        async move {
            run_task_heartbeat_loop(store, lease_guard, stop_token, interval, lease_ttl).await;
        }
        .in_current_span()
        .with_current_dispatch(),
    )
}

/// Evaluates one persisted heartbeat result and updates the in-memory lease guard.
///
/// A store failure is edge-triggered per lease (#294 P3): the first failure of a run is a WARN,
/// repeats are DEBUG, and the first renewal after it is an INFO.
///
/// # Errors
///
/// Returns an error when the heartbeat loses its lease or the store operation fails.
pub fn evaluate_heartbeat_result<Error>(
    lease_guard: &TaskLeaseGuard,
    result: std::result::Result<TaskHeartbeatOutcome, Error>,
) -> std::result::Result<(), Error>
where
    Error: From<TaskCoreError> + std::error::Error + 'static,
{
    let lease = lease_guard.lease();
    match result {
        Ok(TaskHeartbeatOutcome::Renewed) => {
            lease_guard.record_renewed();
            if lease_guard.heartbeat_failures().recovered() {
                aster_forge_logging::info!(
                    task_id = lease.task_id,
                    processing_token = lease.processing_token,
                    "background task heartbeat recovered"
                );
            }
            Ok(())
        }
        Ok(TaskHeartbeatOutcome::Lost) => {
            // The execution reports the stop (`reason = "lease_lost"`) when it sees the error.
            aster_forge_logging::debug!(
                task_id = lease.task_id,
                processing_token = lease.processing_token,
                "background task lease lost; stopping outdated worker"
            );
            Err(lease_guard.mark_lost().into())
        }
        Ok(TaskHeartbeatOutcome::CancellationRequested) => {
            Err(lease_guard.mark_cancel_requested().into())
        }
        Err(error) => {
            let error = &error as &dyn std::error::Error;
            if lease_guard.heartbeat_failures().failed() {
                aster_forge_logging::warn!(
                    task_id = lease.task_id,
                    processing_token = lease.processing_token,
                    error,
                    "background task heartbeat update failed; retrying next heartbeat"
                );
            } else {
                aster_forge_logging::debug!(
                    task_id = lease.task_id,
                    processing_token = lease.processing_token,
                    error,
                    "background task heartbeat update failed; retrying next heartbeat"
                );
            }
            lease_guard.ensure_active().map_err(Error::from)
        }
    }
}

/// Stops and awaits a heartbeat worker.
pub async fn stop_task_heartbeat(stop_token: CancellationToken, heartbeat_handle: JoinHandle<()>) {
    stop_token.cancel();
    if let Err(_error) = heartbeat_handle.await {
        aster_forge_logging::warn!(
            error_kind = "join_error",
            "background task heartbeat worker stopped unexpectedly"
        );
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    use tokio_util::sync::CancellationToken;

    use super::{
        TaskHeartbeatOutcome, TaskHeartbeatStore, evaluate_heartbeat_result,
        run_task_heartbeat_loop, spawn_task_heartbeat_with_interval, stop_task_heartbeat,
    };
    use crate::{LeaseTtl, TaskCoreError, TaskLease, TaskLeaseGuard};

    /// The lease every test heartbeat renews.
    const TEST_TTL: LeaseTtl = LeaseTtl::from_secs(std::num::NonZeroU32::new(60).unwrap());

    struct TestHeartbeatStore {
        touches: Arc<AtomicUsize>,
        should_match: Arc<AtomicBool>,
    }

    #[async_trait::async_trait]
    impl TaskHeartbeatStore for TestHeartbeatStore {
        type Error = TaskCoreError;

        async fn touch_task_heartbeat(
            &self,
            _lease: TaskLease,
            lease_ttl: LeaseTtl,
        ) -> std::result::Result<TaskHeartbeatOutcome, Self::Error> {
            // The store dates the renewal itself; Forge hands it only the lease length.
            assert_eq!(lease_ttl, TEST_TTL);
            self.touches.fetch_add(1, Ordering::SeqCst);
            Ok(self.should_match.load(Ordering::SeqCst).into())
        }
    }

    #[test]
    fn heartbeat_result_records_successful_renewal() {
        let guard = TaskLeaseGuard::new(TaskLease::new(7, 2), Duration::from_mins(1));

        evaluate_heartbeat_result::<TaskCoreError>(&guard, Ok(TaskHeartbeatOutcome::Renewed))
            .expect("heartbeat should renew");

        guard.ensure_active().expect("lease should remain active");
    }

    #[test]
    fn heartbeat_result_marks_lost_on_false_update() {
        let guard = TaskLeaseGuard::new(TaskLease::new(7, 2), Duration::from_mins(1));

        let error =
            evaluate_heartbeat_result::<TaskCoreError>(&guard, Ok(TaskHeartbeatOutcome::Lost))
                .expect_err("false update should lose lease");

        assert!(error.is_task_lease_lost());
        assert!(
            guard
                .ensure_active()
                .is_err_and(|error| error.is_task_lease_lost())
        );
    }

    #[test]
    fn user_cancellation_is_distinct_from_shutdown_and_lease_loss() {
        let guard = TaskLeaseGuard::new(TaskLease::new(7, 2), Duration::from_mins(1));
        let error = evaluate_heartbeat_result::<TaskCoreError>(
            &guard,
            Ok(TaskHeartbeatOutcome::CancellationRequested),
        )
        .unwrap_err();
        assert!(error.is_task_cancellation_requested());
        assert!(!error.is_task_worker_shutdown_requested());
        assert!(
            guard
                .ensure_active()
                .unwrap_err()
                .is_task_cancellation_requested()
        );
    }

    #[test]
    fn heartbeat_result_keeps_retrying_transient_error_before_timeout() {
        let guard = TaskLeaseGuard::new(TaskLease::new(7, 2), Duration::from_mins(1));

        evaluate_heartbeat_result(
            &guard,
            Err(TaskCoreError::ProcessingTokenOverflow { task_id: 7 }),
        )
        .expect("transient error should keep lease alive before timeout");
    }

    /// A heartbeat outage of one lease logs one WARN with the error, DEBUG repeats, and one INFO
    /// at the next renewal; each clone of the guard shares the run.
    #[test]
    fn heartbeat_failures_are_edge_triggered_per_lease() {
        use aster_forge_logging::Level;
        use aster_forge_logging::test_support::CapturedLogs;

        const FAILED: &str = "background task heartbeat update failed; retrying next heartbeat";
        let guard = TaskLeaseGuard::new(TaskLease::new(7, 2), Duration::from_mins(1));
        let logs = CapturedLogs::new();
        logs.capture(|| {
            for _ in 0..3 {
                // Each heartbeat sees a clone of the guard; clones share one run.
                let guard = guard.clone();
                evaluate_heartbeat_result(
                    &guard,
                    Err(TaskCoreError::ProcessingTokenOverflow { task_id: 7 }),
                )
                .expect("a transient failure keeps the lease");
            }
            evaluate_heartbeat_result(
                &guard,
                Ok::<_, TaskCoreError>(TaskHeartbeatOutcome::Renewed),
            )
            .expect("renewed");
            evaluate_heartbeat_result(
                &guard,
                Ok::<_, TaskCoreError>(TaskHeartbeatOutcome::Renewed),
            )
            .expect("renewed");
        });
        let events = logs.events();
        let failures = events
            .iter()
            .filter(|event| event.message == FAILED)
            .collect::<Vec<_>>();
        assert_eq!(
            failures.iter().map(|event| event.level).collect::<Vec<_>>(),
            [Level::Warn, Level::Debug, Level::Debug],
            "{}",
            logs.text()
        );
        assert!(failures[0].field("error").is_some(), "{:?}", failures[0]);
        let recovered = events
            .iter()
            .filter(|event| event.message == "background task heartbeat recovered")
            .collect::<Vec<_>>();
        assert_eq!(recovered.len(), 1, "{}", logs.text());
        assert_eq!(recovered[0].level, Level::Info);
    }

    #[test]
    fn heartbeat_result_stops_after_renewal_timeout() {
        let guard = TaskLeaseGuard::new(TaskLease::new(7, 2), Duration::ZERO);

        let error = evaluate_heartbeat_result(
            &guard,
            Err(TaskCoreError::ProcessingTokenOverflow { task_id: 7 }),
        )
        .expect_err("timed-out lease should stop after transient error");

        assert!(error.is_task_lease_renewal_timed_out());
    }

    #[tokio::test]
    async fn heartbeat_loop_runs_until_stopped() {
        let touches = Arc::new(AtomicUsize::new(0));
        let store = TestHeartbeatStore {
            touches: touches.clone(),
            should_match: Arc::new(AtomicBool::new(true)),
        };
        let stop_token = CancellationToken::new();
        let guard = TaskLeaseGuard::new(TaskLease::new(7, 2), Duration::from_mins(1));

        let handle = tokio::spawn(run_task_heartbeat_loop(
            store,
            guard,
            stop_token.clone(),
            Duration::from_millis(1),
            TEST_TTL,
        ));

        while touches.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }

        stop_task_heartbeat(stop_token, handle).await;
        assert!(touches.load(Ordering::SeqCst) >= 1);
    }

    #[tokio::test]
    async fn spawned_heartbeat_worker_can_be_stopped() {
        let touches = Arc::new(AtomicUsize::new(0));
        let store = TestHeartbeatStore {
            touches: touches.clone(),
            should_match: Arc::new(AtomicBool::new(true)),
        };
        let stop_token = CancellationToken::new();
        let guard = TaskLeaseGuard::new(TaskLease::new(7, 2), Duration::from_mins(1));

        let handle = spawn_task_heartbeat_with_interval(
            store,
            guard,
            stop_token.clone(),
            Duration::from_millis(1),
            TEST_TTL,
        );

        while touches.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }

        stop_task_heartbeat(stop_token, handle).await;
        assert!(touches.load(Ordering::SeqCst) >= 1);
    }

    #[tokio::test]
    async fn heartbeat_loop_stops_when_persisted_lease_is_lost() {
        let touches = Arc::new(AtomicUsize::new(0));
        let store = TestHeartbeatStore {
            touches: touches.clone(),
            should_match: Arc::new(AtomicBool::new(false)),
        };
        let guard = TaskLeaseGuard::new(TaskLease::new(7, 2), Duration::from_mins(1));

        run_task_heartbeat_loop(
            store,
            guard,
            CancellationToken::new(),
            Duration::from_millis(1),
            TEST_TTL,
        )
        .await;

        assert_eq!(touches.load(Ordering::SeqCst), 1);
    }
}
