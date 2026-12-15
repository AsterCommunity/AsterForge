//! A finish retried in place after a conflict, a handler that ignores its stop keeping its lease,
//! an operator readmitting a task set aside, a panicking hook, a measured lease takeover, the
//! wake after a requeue Forge commits, and cancellations finished on a paused lane.

use super::*;
use crate::{RetryOutcome, TaskMetric, TaskMetricsRecorder};

pub(super) async fn contract(backend: Backend) {
    a_conflict_in_the_hook_is_retried_in_place(backend).await;
    a_handler_that_ignores_its_stop_keeps_its_lease(backend).await;
    an_operator_readmits_a_task_set_aside(backend).await;
    a_retry_of_a_task_not_set_aside_is_refused(backend).await;
    in_place_retries_run_out(backend).await;
    a_panicking_hook_counts_as_a_failed_finish(backend).await;
    a_takeover_is_measured(backend).await;
    #[cfg(feature = "test-support")]
    forge_wakes_the_consumers_after_its_own_requeue(backend).await;
    a_paused_lane_still_finishes_cancellations(backend).await;
    #[cfg(feature = "database-container-tests")]
    if matches!(backend, Backend::Postgres) {
        a_commit_conflict_is_retried_in_place().await;
    }
}

/// A hook error the kind classifies as automatically retryable (a deadlock, a conflict) runs the
/// whole finishing transaction again before anything counts: no failed finish, one success.
async fn a_conflict_in_the_hook_is_retried_in_place(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let seen = Arc::new(Seen::default());
    let (queue, consumers) = consumer::<1>(&tasks, &seen);
    let id = enqueue(&tasks, &queue, Script::Return(5)).await;
    inject(&seen.hook_conflicts, 1);
    assert_eq!(run_due(&tasks, &consumers, at(1)).await, 1);
    let row = tasks.row(id).await;
    assert_eq!((row.status.as_str(), row.attempt_count), ("succeeded", 0));
    assert_eq!(row.quarantined_at, None, "one attempt budget, never spent");
    assert_eq!(hooks(&seen), ["succeeded 5", "succeeded 5"]);
    tasks.close().await;
}

/// A COMMIT that fails with a serialization failure (`PostgreSQL`: a deferred trigger raising
/// SQLSTATE 40001) runs the finishing transaction again: no failed finish.
#[cfg(feature = "database-container-tests")]
async fn a_commit_conflict_is_retried_in_place() {
    let tasks = Tasks::open(Backend::Postgres).await;
    let seen = Arc::new(Seen::default());
    let (queue, consumers) = consumer::<1>(&tasks, &seen);
    let id = enqueue(&tasks, &queue, Script::Return(6)).await;
    inject(&seen.commit_conflicts, 1);
    assert_eq!(run_due(&tasks, &consumers, at(1)).await, 1);
    let row = tasks.row(id).await;
    assert_eq!((row.status.as_str(), row.attempt_count), ("succeeded", 0));
    assert_eq!(hooks(&seen).len(), 2, "the finish ran twice");
    tasks.close().await;
}

/// A handler told to stop (here: its state was refused) that does not return keeps renewing its
/// lease: a claim long past the first lease finds it held, so no second worker runs it. Once it
/// returns, the attempt fails with the refused state.
async fn a_handler_that_ignores_its_stop_keeps_its_lease(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let seen = Arc::new(Seen::default());
    let config = TaskRunConfig {
        lease_ttl: LeaseTtl::secs::<1>(),
        heartbeat: Duration::from_millis(100),
        ..run_config()
    };
    let (queue, consumers) = consumer_with::<1>(&tasks, &seen, config, Settings(4), None);
    let id = enqueue(&tasks, &queue, Script::BadStateThenWait).await;
    tasks.at(at(1));
    let task = consumers.lanes[0]
        .claim(1)
        .await
        .expect("claim")
        .pop()
        .expect("claimed");
    // Long past the claim's lease (it ends at 2): only a heartbeat can keep it.
    tasks.at(at(30));
    let worker = consumers.lanes[0].execute(task, CancellationToken::new());
    let rival = async {
        // Wait for a heartbeat written at 30, after the handler was told to stop.
        let mut reads: u32 = 0;
        while tasks.row(id).await.last_heartbeat_at != Some(at(30)) {
            reads = reads.saturating_add(1);
            assert!(reads < 100_000, "no heartbeat was written");
            tokio::task::yield_now().await;
        }
        let reclaimed = consumers.lanes[0].claim(1).await.expect("claim");
        seen.release.notify_one();
        reclaimed
    };
    let (executed, reclaimed) = tokio::join!(worker, rival);
    executed.expect("execute");
    assert!(
        reclaimed.is_empty(),
        "a second worker took it: {reclaimed:?}"
    );
    let row = tasks.row(id).await;
    assert_eq!(
        (row.status.as_str(), row.error_code.as_deref()),
        ("failed", Some("state"))
    );
    tasks.close().await;
}

/// An operator's retry of a task that is queued again or canceling, but not set aside, changes
/// nothing: only a task set aside for its finish is readmitted.
async fn a_retry_of_a_task_not_set_aside_is_refused(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let seen = Arc::new(Seen::default());
    let (queue, consumers) = consumer::<3>(&tasks, &seen);
    let retrying = enqueue(&tasks, &queue, Script::Fail).await;
    assert_eq!(run_due(&tasks, &consumers, at(1)).await, 1);
    assert_eq!(tasks.row(retrying).await.status, "retry");
    let canceling = enqueue(&tasks, &queue, Script::Return(1)).await;
    tasks.at(at(2));
    let requested = with_transaction(&tasks.db, async |txn| queue.cancel_in(txn, canceling).await)
        .await
        .expect("cancel");
    assert!(matches!(requested, CancelOutcome::Requested(_)));
    for id in [retrying, canceling] {
        let before = tasks.row(id).await;
        let retried = with_transaction(&tasks.db, async |txn| queue.retry_in(txn, id).await)
            .await
            .expect("retry");
        assert!(matches!(retried, RetryOutcome::NotFailed(_)), "{retried:?}");
        assert_eq!(tasks.row(id).await, before, "nothing changed");
    }
    tasks.close().await;
}

/// Hook errors the kind classifies as automatic run the finish again only within the deadlock
/// budget: past it, the finish counts as failed once.
async fn in_place_retries_run_out(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let seen = Arc::new(Seen::default());
    let (queue, consumers) = consumer::<3>(&tasks, &seen);
    let id = enqueue(&tasks, &queue, Script::Return(4)).await;
    inject(&seen.hook_conflicts, u32::MAX);
    assert_eq!(run_due(&tasks, &consumers, at(1)).await, 1);
    let row = tasks.row(id).await;
    assert_eq!(
        (
            row.status.as_str(),
            row.attempt_count,
            row.error_code.as_deref()
        ),
        ("retry", 1, Some("script"))
    );
    assert_eq!(
        hooks(&seen).len(),
        4,
        "the first run and three in-place retries"
    );
    tasks.close().await;
}

/// An operator's retry readmits a task set aside for its finish: the mark is lifted, its attempts
/// reset, and it runs again.
async fn an_operator_readmits_a_task_set_aside(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let seen = Arc::new(Seen::default());
    let (queue, consumers) = consumer::<2>(&tasks, &seen);
    let id = enqueue(&tasks, &queue, Script::Return(8)).await;
    inject(&seen.hook_failures, 2);
    assert_eq!(run_due(&tasks, &consumers, at(1)).await, 1);
    assert_eq!(run_due(&tasks, &consumers, at(100)).await, 1);
    assert!(tasks.row(id).await.quarantined_at.is_some(), "set aside");
    tasks.at(at(200));
    let retried = with_transaction(&tasks.db, async |txn| queue.retry_in(txn, id).await)
        .await
        .expect("retry");
    assert!(matches!(retried, RetryOutcome::Requeued(_)), "{retried:?}");
    let row = tasks.row(id).await;
    assert_eq!(
        (row.quarantined_at, row.quarantined_for, row.attempt_count),
        (None, None, 0)
    );
    assert_eq!(run_due(&tasks, &consumers, at(200)).await, 1);
    assert_eq!(tasks.row(id).await.status, "succeeded");
    tasks.close().await;
}

/// A panic in `on_finished_in` rolls the finish back and counts as a failed finish, code `panic`.
async fn a_panicking_hook_counts_as_a_failed_finish(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let seen = Arc::new(Seen::default());
    let (queue, consumers) = consumer::<2>(&tasks, &seen);
    let id = enqueue(&tasks, &queue, Script::Return(9)).await;
    inject(&seen.hook_panics, 1);
    assert_eq!(run_due(&tasks, &consumers, at(1)).await, 1);
    let row = tasks.row(id).await;
    assert_eq!(
        (
            row.status.as_str(),
            row.error_code.as_deref(),
            row.attempt_count
        ),
        ("retry", Some("panic"), 1)
    );
    tasks.close().await;
}

/// Every measurement, in order.
#[derive(Default)]
struct Recorded(Mutex<Vec<TaskMetric>>);

impl TaskMetricsRecorder for Recorded {
    fn record(&self, metric: TaskMetric) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(metric);
    }
}

/// A claim of a task whose worker's lease ended is measured as a takeover; a queued task's is
/// not.
async fn a_takeover_is_measured(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let seen = Arc::new(Seen::default());
    let recorded = Arc::new(Recorded::default());
    let (queue, consumers) = consumer_with::<1>(
        &tasks,
        &seen,
        run_config(),
        Settings(4),
        Some(recorded.clone()),
    );
    enqueue(&tasks, &queue, Script::Return(1)).await;
    // A worker that vanished holds it.
    tasks
        .at(at(1))
        .claim(&super::super::executor::lane(&["scripted"], 1, None))
        .await
        .expect("claim");
    assert_eq!(run_due(&tasks, &consumers, at(1_000)).await, 1);
    enqueue(&tasks, &queue, Script::Return(2)).await;
    assert_eq!(run_due(&tasks, &consumers, at(1_001)).await, 1);
    let takeovers = recorded
        .0
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .filter(|metric| matches!(metric, TaskMetric::LeaseTakeover { .. }))
        .count();
    assert_eq!(takeovers, 1);
    tasks.close().await;
}

/// A failure the kind retries is requeued by Forge's own transaction, which wakes the consumers.
#[cfg(feature = "test-support")]
async fn forge_wakes_the_consumers_after_its_own_requeue(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let seen = Arc::new(Seen::default());
    let (queue, consumers) = consumer::<3>(&tasks, &seen);
    let id = enqueue(&tasks, &queue, Script::Fail).await;
    let mut woken = queue.wakeup.observe();
    assert_eq!(run_due(&tasks, &consumers, at(1)).await, 1);
    assert_eq!(tasks.row(id).await.status, "retry");
    assert!(woken.take(), "the requeue woke the consumers");
    tasks.close().await;
}

/// A paused lane (no local workers) still has its tasks' cancellations finished: they take no
/// quota, and the handler never runs.
async fn a_paused_lane_still_finishes_cancellations(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let seen = Arc::new(Seen::default());
    let (queue, consumers) = consumer_with::<1>(&tasks, &seen, run_config(), Settings(0), None);
    let id = enqueue(&tasks, &queue, Script::Return(3)).await;
    tasks.at(at(1));
    let requested = with_transaction(&tasks.db, async |txn| queue.cancel_in(txn, id).await)
        .await
        .expect("cancel");
    assert!(matches!(requested, CancelOutcome::Requested(_)));
    assert_eq!(consumers.lanes[0].concurrency(), 0, "the lane is paused");
    let claimed = consumers.cancellations.claim(4).await.expect("claim");
    assert_eq!(claimed.len(), 1);
    for task in claimed {
        consumers
            .cancellations
            .execute(task, CancellationToken::new())
            .await
            .expect("execute");
    }
    assert_eq!(tasks.row(id).await.status, "canceled");
    assert_eq!(seen.runs.load(Ordering::SeqCst), 0);
    assert_eq!(hooks(&seen), ["canceled"]);
    tasks.close().await;
}
