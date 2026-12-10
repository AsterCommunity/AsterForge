#![expect(
    clippy::arithmetic_side_effects,
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use tokio_util::sync::CancellationToken;

use super::{
    ClaimedTaskExecutionConfig, ClaimedTaskExecutionStore, ExecutableTaskRecord,
    TaskPermanentFailure, TaskRetryUpdate, process_claimed_task, retry_delay,
    run_claimed_task_batch_with_store,
};
use crate::{
    DispatchStats, LeaseTtl, TaskCoreError, TaskExecutionContext, TaskHeartbeatStore, TaskLease,
    TaskRecord, TaskRetryClass, default_task_retry_delay_secs,
};
use aster_forge_utils::time::LATEST_STORABLE;

/// A retry update for `delay_secs`, as the runtime builds it.
fn retry_update(delay_secs: i64) -> TaskRetryUpdate<'static> {
    TaskRetryUpdate {
        attempt_count: 1,
        retry_delay: retry_delay(delay_secs),
        storage_error: "",
        display_error: "",
    }
}

/// A heartbeat that cannot renew the lease before the renewal timeout derived from it is refused
/// before any task runs: a 60 s lease with 40 s heartbeats would time out a healthy task at 20 s.
#[test]
fn a_heartbeat_slower_than_half_the_lease_is_refused() {
    let minute = LeaseTtl::secs::<60>();
    for heartbeat in [
        Duration::ZERO,
        Duration::from_secs(30),
        Duration::from_secs(40),
    ] {
        assert!(
            matches!(
                ClaimedTaskExecutionConfig::new(heartbeat, minute, default_task_retry_delay_secs),
                Err(TaskCoreError::HeartbeatTooSlow { .. })
            ),
            "{heartbeat:?}"
        );
    }
    for heartbeat in [Duration::from_secs(10), Duration::from_secs(29)] {
        assert!(
            ClaimedTaskExecutionConfig::new(heartbeat, minute, default_task_retry_delay_secs)
                .is_ok(),
            "{heartbeat:?}"
        );
    }
    // A one-second lease: its renewal timeout's one-second floor must not let a 750 ms heartbeat
    // (more than half the lease) through, while a 10 ms one stays valid.
    let second = LeaseTtl::secs::<1>();
    assert!(matches!(
        ClaimedTaskExecutionConfig::new(
            Duration::from_millis(750),
            second,
            default_task_retry_delay_secs
        ),
        Err(TaskCoreError::HeartbeatTooSlow { .. })
    ));
    assert!(
        ClaimedTaskExecutionConfig::new(
            Duration::from_millis(10),
            second,
            default_task_retry_delay_secs
        )
        .is_ok()
    );
}

/// A product's retry delay is not trusted: negative retries at the store's reading, a huge one
/// is capped at the latest storable time, and nothing panics inside chrono's operators (#219).
#[test]
fn retry_at_never_panics_and_never_schedules_before_the_reading() {
    let now = DateTime::<Utc>::from_timestamp(1_800_000_000, 0).unwrap();
    assert_eq!(
        retry_update(5).retry_at(now),
        now + chrono::TimeDelta::seconds(5)
    );
    assert_eq!(retry_update(0).retry_at(now), now);
    assert_eq!(retry_update(-30).retry_at(now), now);
    assert_eq!(retry_update(i64::MIN).retry_at(now), now);
    assert_eq!(retry_update(i64::MAX).retry_at(now), LATEST_STORABLE);
    assert_eq!(retry_update(1).retry_at(LATEST_STORABLE), LATEST_STORABLE);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TestKind {
    Example,
}

impl std::fmt::Display for TestKind {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("example")
    }
}

#[derive(Debug, Clone)]
struct TestTask {
    id: i64,
    attempt_count: i32,
    max_attempts: i32,
    order: i32,
    cancel_requested: bool,
}

impl TaskRecord<TestKind> for TestTask {
    fn id(&self) -> i64 {
        self.id
    }

    fn kind(&self) -> TestKind {
        TestKind::Example
    }

    fn payload_json(&self) -> &'static str {
        "{}"
    }

    fn result_json(&self) -> Option<&str> {
        None
    }
}

impl ExecutableTaskRecord<TestKind> for TestTask {
    fn cancellation_requested(&self) -> bool {
        self.cancel_requested
    }
    fn attempt_count(&self) -> i32 {
        self.attempt_count
    }

    fn max_attempts(&self) -> i32 {
        self.max_attempts
    }
}

#[derive(Debug, thiserror::Error)]
enum TestError {
    #[error("{0}")]
    Core(#[from] TaskCoreError),
    #[error("{0}")]
    Business(String),
}

#[derive(Debug, Default, Clone, Copy)]
enum OutcomeWrite {
    #[default]
    Commit,
    Stale,
    Cancel,
}

#[derive(Debug, Default)]
struct StoreState {
    process_results: VecDeque<std::result::Result<(), TestError>>,
    process_gate: Option<Arc<tokio::sync::Notify>>,
    cancellation_gate: Option<Arc<tokio::sync::Notify>>,
    cancellation_checks: usize,
    confirmations: usize,
    /// A cancellation request that commits after the handler returned, before the confirmation.
    cancel_before_confirmation: bool,
    /// The confirmation result: `Err` holds a business failure message.
    success_confirmation: Option<std::result::Result<bool, String>>,
    heartbeat_touches: usize,
    failed: usize,
    retried: usize,
    released: usize,
    cancel_requested: bool,
    canceled: usize,
    retry_write: OutcomeWrite,
    failed_write: OutcomeWrite,
    wakes: usize,
    transitions: Vec<&'static str>,
    processed_order: Vec<i64>,
    last_failed_steps: Option<String>,
}

#[derive(Clone)]
struct TestStore {
    state: Arc<Mutex<StoreState>>,
}

impl TestStore {
    fn with_results(results: Vec<std::result::Result<(), TestError>>) -> Self {
        Self {
            state: Arc::new(Mutex::new(StoreState {
                process_results: results.into(),
                ..StoreState::default()
            })),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, StoreState> {
        self.state.lock().expect("store state should lock")
    }
}

#[async_trait::async_trait]
impl TaskHeartbeatStore for TestStore {
    type Error = TestError;

    async fn touch_task_heartbeat(
        &self,
        _lease: TaskLease,
        _lease_ttl: LeaseTtl,
    ) -> std::result::Result<crate::TaskHeartbeatOutcome, Self::Error> {
        self.state().heartbeat_touches += 1;
        Ok(crate::TaskHeartbeatOutcome::Renewed)
    }
}

#[async_trait::async_trait]
impl ClaimedTaskExecutionStore<TestTask, TestKind> for TestStore {
    async fn confirm_task_succeeded(
        &self,
        _: &TestTask,
        _: TaskLease,
    ) -> std::result::Result<bool, Self::Error> {
        let mut state = self.state();
        state.confirmations += 1;
        if std::mem::take(&mut state.cancel_before_confirmation) {
            state.cancel_requested = true;
        }
        match &state.success_confirmation {
            Some(value) => value.clone().map_err(TestError::Business),
            // As the contract requires: a requested cancellation excludes success.
            None => Ok(!state.cancel_requested),
        }
    }

    fn is_cancellation_requested_error(&self, error: &Self::Error) -> bool {
        matches!(error,TestError::Core(error) if error.is_task_cancellation_requested())
    }
    async fn cancel_task_if_requested(
        &self,
        _: &TestTask,
        _: TaskLease,
    ) -> std::result::Result<bool, Self::Error> {
        let gate = {
            let mut state = self.state();
            state.cancellation_checks += 1;
            state.cancellation_gate.clone()
        };
        if let Some(gate) = gate {
            gate.notified().await;
        }
        let mut state = self.state();
        if state.cancel_requested {
            state.cancel_requested = false;
            state.canceled += 1;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    async fn process_task(
        &self,
        task: &TestTask,
        context: TaskExecutionContext,
    ) -> std::result::Result<(), Self::Error> {
        let (gate, result) = {
            let mut state = self.state();
            state.processed_order.push(task.id);
            (
                state.process_gate.clone(),
                state.process_results.pop_front().unwrap_or(Ok(())),
            )
        };
        if let Some(gate) = gate {
            gate.notified().await;
            context.ensure_active()?;
        }
        result
    }

    fn is_lease_lost_error(&self, error: &Self::Error) -> bool {
        matches!(error, TestError::Core(error) if error.is_task_lease_lost())
    }

    fn is_lease_renewal_timed_out_error(&self, error: &Self::Error) -> bool {
        matches!(error, TestError::Core(error) if error.is_task_lease_renewal_timed_out())
    }

    fn is_worker_shutdown_requested_error(&self, error: &Self::Error) -> bool {
        matches!(error, TestError::Core(error) if error.is_task_worker_shutdown_requested())
    }

    fn retry_class(&self, _task: &TestTask, error: &Self::Error) -> TaskRetryClass {
        match error {
            TestError::Business(message) if message == "never" => TaskRetryClass::Never,
            _ => TaskRetryClass::Auto,
        }
    }

    fn storage_error(&self, error: &Self::Error) -> String {
        error.to_string()
    }

    fn display_error(&self, storage_error: &str) -> String {
        storage_error.to_string()
    }

    async fn mark_task_failed(
        &self,
        _task: &TestTask,
        _lease: TaskLease,
        failure: TaskPermanentFailure<'_>,
    ) -> std::result::Result<bool, Self::Error> {
        let mut state = self.state();
        match state.failed_write {
            OutcomeWrite::Stale => return Ok(false),
            OutcomeWrite::Cancel => {
                state.cancel_requested = true;
                return Ok(false);
            }
            OutcomeWrite::Commit => {}
        }
        // The store dates the failure and builds the failed steps itself (#404).
        state.failed += 1;
        state.last_failed_steps = Some(format!("failed:{}", failure.display_error));
        Ok(true)
    }

    async fn mark_task_retry(
        &self,
        _task: &TestTask,
        _lease: TaskLease,
        retry: TaskRetryUpdate<'_>,
    ) -> std::result::Result<bool, Self::Error> {
        // The product's delay for the new attempt count; the store dates it (#404).
        assert_eq!(
            retry.retry_delay,
            retry_delay(default_task_retry_delay_secs(retry.attempt_count))
        );
        let mut state = self.state();
        match state.retry_write {
            OutcomeWrite::Cancel => {
                state.cancel_requested = true;
                Ok(false)
            }
            OutcomeWrite::Stale => Ok(false),
            OutcomeWrite::Commit => {
                state.retried += 1;
                Ok(true)
            }
        }
    }

    async fn release_task_for_shutdown(
        &self,
        _task: &TestTask,
        _lease: TaskLease,
    ) -> std::result::Result<bool, Self::Error> {
        self.state().released += 1;
        Ok(true)
    }

    fn record_task_transition(&self, _task: &TestTask, status: &'static str) {
        self.state().transitions.push(status);
    }

    fn wake_dispatcher(&self) {
        self.state().wakes += 1;
    }
}

type TestExecutionConfig = ClaimedTaskExecutionConfig<fn(i32) -> i64>;

fn config() -> TestExecutionConfig {
    // A two-minute lease with 30-second heartbeats: a 90-second renewal timeout.
    ClaimedTaskExecutionConfig::new(
        Duration::from_secs(30),
        LeaseTtl::secs::<120>(),
        default_task_retry_delay_secs as fn(i32) -> i64,
    )
    .expect("a heartbeat well inside the lease")
}

fn task(id: i64, attempt_count: i32, max_attempts: i32) -> TestTask {
    TestTask {
        id,
        attempt_count,
        max_attempts,
        cancel_requested: false,
        order: i32::try_from(id).expect("test id should fit in i32"),
    }
}

#[tokio::test]
async fn process_claimed_task_records_success() {
    let store = TestStore::with_results(vec![Ok(())]);

    let outcome = process_claimed_task(
        store.clone(),
        task(7, 0, 3),
        TaskLease::new(7, 2),
        CancellationToken::new(),
        config(),
    )
    .await
    .expect("task should succeed");

    assert_eq!(outcome.succeeded, 1);
    assert_eq!(store.state().transitions, vec!["succeeded"]);
}

#[tokio::test]
async fn process_claimed_task_retries_auto_failure_with_budget() {
    let store = TestStore::with_results(vec![Err(TestError::Business("retry".to_string()))]);

    let outcome = process_claimed_task(
        store.clone(),
        task(7, 0, 3),
        TaskLease::new(7, 2),
        CancellationToken::new(),
        config(),
    )
    .await
    .expect("task should retry");

    assert_eq!(outcome.retried, 1);
    let state = store.state();
    assert_eq!(state.retried, 1);
    assert_eq!(state.wakes, 1);
    assert_eq!(state.transitions, vec!["retry"]);
}

#[tokio::test]
async fn process_claimed_task_fails_when_retry_budget_is_exhausted() {
    let store = TestStore::with_results(vec![Err(TestError::Business("retry".to_string()))]);

    let outcome = process_claimed_task(
        store.clone(),
        task(7, 2, 3),
        TaskLease::new(7, 2),
        CancellationToken::new(),
        config(),
    )
    .await
    .expect("task should fail permanently");

    assert_eq!(outcome.failed, 1);
    let state = store.state();
    assert_eq!(state.failed, 1);
    assert_eq!(state.last_failed_steps.as_deref(), Some("failed:retry"));
    assert_eq!(state.transitions, vec!["failed"]);
}

#[tokio::test]
async fn process_claimed_task_releases_shutdown_without_failure() {
    let lease = TaskLease::new(7, 2);
    let store = TestStore::with_results(vec![Err(TestError::Core(
        TaskCoreError::WorkerShutdownRequested {
            task_id: lease.task_id,
            processing_token: lease.processing_token,
        },
    ))]);

    let outcome = process_claimed_task(
        store.clone(),
        task(7, 0, 3),
        lease,
        CancellationToken::new(),
        config(),
    )
    .await
    .expect("shutdown should release");

    assert_eq!(outcome, crate::TaskDispatchOutcome::default());
    let state = store.state();
    assert_eq!(state.released, 1);
    assert_eq!(state.wakes, 1);
    assert_eq!(state.failed, 0);
    assert_eq!(state.retried, 0);
    assert_eq!(state.transitions, [] as [&str; 0]);
}

#[tokio::test]
async fn batch_runner_sorts_and_aggregates_claimed_tasks() {
    let store = TestStore::with_results(vec![Ok(()), Ok(())]);
    let claimed = vec![
        (task(2, 0, 3), TaskLease::new(2, 1)),
        (task(1, 0, 3), TaskLease::new(1, 1)),
    ];

    let stats = run_claimed_task_batch_with_store(
        store.clone(),
        claimed,
        |(task, _)| task.order,
        CancellationToken::new(),
        config(),
    )
    .await
    .expect("batch should succeed");

    assert_eq!(
        stats,
        DispatchStats {
            canceled: 0,
            claimed: 0,
            succeeded: 2,
            retried: 0,
            failed: 0,
        }
    );
    assert_eq!(store.state().processed_order, vec![1, 2]);
}
#[tokio::test]
async fn reclaimed_cancellation_never_runs_the_product_handler() {
    let store = TestStore::with_results(vec![Ok(())]);
    store.state().cancel_requested = true;
    let mut task = task(7, 0, 3);
    task.cancel_requested = true;
    let result = process_claimed_task(
        store.clone(),
        task,
        TaskLease::new(7, 2),
        CancellationToken::new(),
        config(),
    )
    .await
    .unwrap();
    assert_eq!(result.canceled, 1);
    assert_eq!(result.succeeded, 0);
    assert_eq!(store.state().processed_order, [] as [i64; 0]);
    assert_eq!(store.state().canceled, 1);
}
#[tokio::test]
async fn a_cancellation_racing_retry_is_acknowledged_instead_of_requeued() {
    let store = TestStore::with_results(vec![Err(TestError::Business("retry".to_string()))]);
    store.state().retry_write = OutcomeWrite::Cancel;
    let result = process_claimed_task(
        store.clone(),
        task(7, 0, 3),
        TaskLease::new(7, 2),
        CancellationToken::new(),
        config(),
    )
    .await
    .unwrap();
    assert_eq!(result.canceled, 1);
    assert_eq!(result.retried, 0);
    assert_eq!(store.state().retried, 0);
    assert_eq!(store.state().transitions, vec!["canceled"]);
}
#[tokio::test]
async fn a_persisted_user_cancel_wins_over_process_shutdown() {
    let store = TestStore::with_results(vec![Ok(())]);
    store.state().cancel_requested = true;
    let stop = CancellationToken::new();
    stop.cancel();
    let result = process_claimed_task(
        store.clone(),
        task(7, 0, 3),
        TaskLease::new(7, 2),
        stop,
        config(),
    )
    .await
    .unwrap();
    assert_eq!(result.canceled, 1);
    assert_eq!(store.state().released, 0);
    assert_eq!(store.state().processed_order, [] as [i64; 0]);
}

#[tokio::test]
async fn cancellation_control_error_is_counted_as_canceled() {
    let store = TestStore::with_results(vec![Err(TestError::Core(
        TaskCoreError::CancellationRequested {
            task_id: 7,
            processing_token: 2,
        },
    ))]);
    store.state().cancel_requested = true;
    let result = process_claimed_task(
        store.clone(),
        task(7, 0, 3),
        TaskLease::new(7, 2),
        CancellationToken::new(),
        config(),
    )
    .await
    .unwrap();
    assert_eq!(result.canceled, 1);
    assert_eq!(result.succeeded, 0);
    assert_eq!(store.state().canceled, 1);
    assert_eq!(store.state().transitions, vec!["canceled"]);
}

#[tokio::test]
async fn stale_cancellation_control_error_does_not_claim_a_cancel_transition() {
    let store = TestStore::with_results(vec![Err(TestError::Core(
        TaskCoreError::CancellationRequested {
            task_id: 7,
            processing_token: 2,
        },
    ))]);
    let result = process_claimed_task(
        store.clone(),
        task(7, 0, 3),
        TaskLease::new(7, 2),
        CancellationToken::new(),
        config(),
    )
    .await
    .unwrap();
    assert_eq!(result, crate::TaskDispatchOutcome::default());
    assert_eq!(store.state().canceled, 0);
    assert_eq!(store.state().transitions, [] as [&str; 0]);
}

#[tokio::test]
async fn retry_and_failure_cas_conflicts_ignore_a_stale_worker() {
    let retry = TestStore::with_results(vec![Err(TestError::Business("retry".to_string()))]);
    retry.state().retry_write = OutcomeWrite::Stale;
    let result = process_claimed_task(
        retry.clone(),
        task(7, 0, 3),
        TaskLease::new(7, 2),
        CancellationToken::new(),
        config(),
    )
    .await
    .unwrap();
    assert_eq!(result, crate::TaskDispatchOutcome::default());
    assert_eq!(retry.state().retried, 0);
    assert_eq!(retry.state().transitions, [] as [&str; 0]);

    let failed = TestStore::with_results(vec![Err(TestError::Business("never".to_string()))]);
    failed.state().failed_write = OutcomeWrite::Stale;
    let result = process_claimed_task(
        failed.clone(),
        task(7, 2, 3),
        TaskLease::new(7, 2),
        CancellationToken::new(),
        config(),
    )
    .await
    .unwrap();
    assert_eq!(result, crate::TaskDispatchOutcome::default());
    assert_eq!(failed.state().failed, 0);
    assert_eq!(failed.state().transitions, [] as [&str; 0]);
}
#[tokio::test(start_paused = true)]
async fn heartbeats_renew_a_handler_waiting_longer_than_its_original_lease() {
    let store = TestStore::with_results(vec![Ok(())]);
    let gate = Arc::new(tokio::sync::Notify::new());
    store.state().process_gate = Some(gate.clone());
    // A one-second lease with 10 ms heartbeats: a one-second renewal timeout, which the
    // three-second wait outlasts.
    let configuration = ClaimedTaskExecutionConfig::new(
        Duration::from_millis(10),
        LeaseTtl::secs::<1>(),
        default_task_retry_delay_secs as fn(i32) -> i64,
    )
    .expect("a heartbeat well inside the lease");
    let worker = tokio::spawn(process_claimed_task(
        store.clone(),
        task(7, 0, 3),
        TaskLease::new(7, 2),
        CancellationToken::new(),
        configuration,
    ));
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(store.state().heartbeat_touches >= 8);
    assert!(!worker.is_finished());
    gate.notify_one();
    assert_eq!(worker.await.unwrap().unwrap().succeeded, 1);
    let touches = store.state().heartbeat_touches;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        store.state().heartbeat_touches,
        touches,
        "execution completion must join heartbeat before return"
    );
}
#[tokio::test]
async fn permanent_failure_racing_a_cancellation_acknowledges_without_failure() {
    let store = TestStore::with_results(vec![Err(TestError::Business("never".to_string()))]);
    store.state().failed_write = OutcomeWrite::Cancel;
    let result = process_claimed_task(
        store.clone(),
        task(7, 0, 3),
        TaskLease::new(7, 2),
        CancellationToken::new(),
        config(),
    )
    .await
    .unwrap();
    assert_eq!(result.canceled, 1);
    assert_eq!(result.failed, 0);
    assert_eq!(store.state().failed, 0);
    assert_eq!(store.state().transitions, vec!["canceled"]);
}

/// A confirmed success is one store call: no cancellation check before or after it (#449).
#[tokio::test]
async fn a_confirmed_success_checks_no_cancellation() {
    let store = TestStore::with_results(vec![Ok(())]);
    let result = process_claimed_task(
        store.clone(),
        task(7, 0, 3),
        TaskLease::new(7, 2),
        CancellationToken::new(),
        config(),
    )
    .await
    .unwrap();
    assert_eq!(result.succeeded, 1);
    assert_eq!(store.state().confirmations, 1);
    assert_eq!(store.state().cancellation_checks, 0);
    assert_eq!(store.state().transitions, vec!["succeeded"]);
}

/// A cancellation that commits between the handler's return and the confirmation wins, as one
/// that committed while the handler ran does.
#[tokio::test]
async fn a_cancellation_before_the_confirmation_wins_over_success() {
    for between in [true, false] {
        let store = TestStore::with_results(vec![Ok(())]);
        if between {
            store.state().cancel_before_confirmation = true;
        } else {
            store.state().cancel_requested = true;
        }
        let result = process_claimed_task(
            store.clone(),
            task(7, 0, 3),
            TaskLease::new(7, 2),
            CancellationToken::new(),
            config(),
        )
        .await
        .unwrap();
        assert_eq!(result.canceled, 1, "between: {between}");
        assert_eq!(result.succeeded, 0, "between: {between}");
        assert_eq!(store.state().confirmations, 1);
        assert_eq!(store.state().cancellation_checks, 1);
        assert_eq!(store.state().transitions, vec!["canceled"]);
    }
}

#[tokio::test(start_paused = true)]
async fn cancellation_ack_wait_keeps_heartbeats_alive_and_rejects_stale_success() {
    let store = TestStore::with_results(vec![Ok(())]);
    let gate = Arc::new(tokio::sync::Notify::new());
    store.state().cancellation_gate = Some(gate.clone());
    // A cancellation was requested, so the success is not confirmed and the worker acknowledges
    // the cancellation.
    store.state().cancel_requested = true;
    // A one-second lease with 10 ms heartbeats: a one-second renewal timeout, which the
    // three-second wait outlasts.
    let configuration = ClaimedTaskExecutionConfig::new(
        Duration::from_millis(10),
        LeaseTtl::secs::<1>(),
        default_task_retry_delay_secs as fn(i32) -> i64,
    )
    .expect("a heartbeat well inside the lease");
    let worker = tokio::spawn(process_claimed_task(
        store.clone(),
        task(7, 0, 3),
        TaskLease::new(7, 2),
        CancellationToken::new(),
        configuration,
    ));
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(store.state().cancellation_checks, 1);
    assert!(
        store.state().heartbeat_touches >= 8,
        "heartbeat must continue while cancel acknowledgement is pending"
    );
    assert!(!worker.is_finished());
    // Another worker takes the task over during the wait: the acknowledgement no longer matches
    // this lease.
    store.state().cancel_requested = false;
    store.state().cancellation_gate = None;
    gate.notify_one();
    assert_eq!(
        worker.await.unwrap().unwrap(),
        crate::TaskDispatchOutcome::default()
    );
    assert_eq!(store.state().transitions, [] as [&str; 0]);
    assert_eq!(store.state().canceled, 0);
    assert_eq!(store.state().confirmations, 1, "no success after the wait");
    let touches = store.state().heartbeat_touches;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(store.state().heartbeat_touches, touches);
}

#[tokio::test(start_paused = true)]
async fn success_confirmation_failure_joins_heartbeat_without_reporting_success() {
    let store = TestStore::with_results(vec![Ok(())]);
    store.state().success_confirmation = Some(Err("confirmation unavailable".to_string()));
    let error = process_claimed_task(
        store.clone(),
        task(7, 0, 3),
        TaskLease::new(7, 2),
        CancellationToken::new(),
        config(),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(&error, TestError::Business(message) if message == "confirmation unavailable"),
        "{error:?}"
    );
    assert_eq!(store.state().transitions, [] as [&str; 0]);
    let touches = store.state().heartbeat_touches;
    tokio::time::sleep(Duration::from_mins(2)).await;
    assert_eq!(store.state().heartbeat_touches, touches);
}

/// A refused retry or failure update is a stale worker (WARN) only when no cancellation won the
/// race; a cancellation that committed first is acknowledged without a warning.
#[tokio::test]
async fn refused_outcome_updates_warn_only_for_a_stale_worker() {
    use aster_forge_logging::Level;
    use aster_forge_logging::test_support::CapturedLogs;

    async fn warnings(write: OutcomeWrite, retry: bool) -> Vec<String> {
        let error = if retry { "retry" } else { "never" };
        let store = TestStore::with_results(vec![Err(TestError::Business(error.to_string()))]);
        if retry {
            store.state().retry_write = write;
        } else {
            store.state().failed_write = write;
        }
        let attempts = if retry { 0 } else { 2 };
        let logs = CapturedLogs::new();
        logs.capture_future(process_claimed_task(
            store,
            task(7, attempts, 3),
            TaskLease::new(7, 2),
            CancellationToken::new(),
            config(),
        ))
        .await
        .unwrap();
        logs.events()
            .into_iter()
            .filter(|event| event.level == Level::Warn)
            .map(|event| event.message)
            .collect()
    }

    assert_eq!(warnings(OutcomeWrite::Cancel, true).await, [] as [&str; 0]);
    assert_eq!(warnings(OutcomeWrite::Cancel, false).await, [] as [&str; 0]);
    assert_eq!(
        warnings(OutcomeWrite::Stale, true).await,
        ["background task lease moved before retry state update; ignoring stale worker"]
    );
    assert_eq!(
        warnings(OutcomeWrite::Stale, false).await,
        ["background task lease moved before failure state update; ignoring stale worker"]
    );
}
