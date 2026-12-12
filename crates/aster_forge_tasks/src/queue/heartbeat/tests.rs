#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use super::{
    TaskHeartbeatOutcome, TaskHeartbeatStore, evaluate_heartbeat_result, run_task_heartbeat_loop,
    spawn_task_heartbeat_with_interval, stop_task_heartbeat,
};
use crate::{LeaseTtl, TaskCoreError, TaskLease, TaskLeaseGuard};

/// The lease every test heartbeat renews.
const TEST_TTL: LeaseTtl = LeaseTtl::secs::<60>();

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
        Ok(if self.should_match.load(Ordering::SeqCst) {
            TaskHeartbeatOutcome::Renewed
        } else {
            TaskHeartbeatOutcome::Lost
        })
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

    let error = evaluate_heartbeat_result::<TaskCoreError>(&guard, Ok(TaskHeartbeatOutcome::Lost))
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
