//! The lane consumers end to end: a claim, the handler's run, and the outcome written with the
//! kind's `on_finished_in` in one transaction; a failed finish retried, then set aside; a
//! cancellation of a queued or a running task finished through the consumer; a refused state.

#![expect(
    clippy::indexing_slicing,
    reason = "test code: a panic fails the test, and each scenario reads top to bottom"
)]

use std::num::NonZeroU32;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use aster_forge_db::ExecuteSql as _;
use aster_forge_db::transaction::{TransactionRef, with_transaction};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use super::*;
use crate::queue::lane::Built;
use crate::{
    BackgroundTaskComponent, CancelOutcome, LaneLimits, LeaseTtl, NewTask, PollIntervals,
    TaskConsumer as _, TaskConsumerConfig, TaskContext, TaskCoreError, TaskEnd, TaskFailure,
    TaskHandler, TaskKind, TaskKindName, TaskLaneName, TaskLaneSettings, TaskProgress, TaskQueue,
    TaskRetryClass, TaskRun, TaskRunConfig, TaskStop, TaskStoreError,
};

pub(super) async fn contract(backend: Backend) {
    a_success_commits_with_its_hook(backend).await;
    a_failed_hook_retries_then_sets_the_task_aside(backend).await;
    max_attempts_bound_the_automatic_retries(backend).await;
    cancellations_finish_through_the_consumer(backend).await;
    a_refused_state_fails_the_attempt(backend).await;
    an_undecodable_payload_fails_for_good(backend).await;
    wiring_mistakes_refuse_to_start(backend).await;
    fences_hold_only_while_the_worker_does(backend).await;
    #[cfg(feature = "test-support")]
    run_due_runs_every_due_task(backend).await;
    review::contract(backend).await;
}

mod review;

const WORK: TaskLaneName = TaskLaneName::new("work");

/// What the test handler does.
#[derive(Debug, Clone, Serialize, Deserialize)]
enum Script {
    Return(u64),
    Fail,
    UntilCanceled,
    BadState,
    /// Saves a state that does not serialize, ignores the error, and runs on until released.
    BadStateThenWait,
    Panic,
}

/// A state that never serializes.
struct Unserializable;

impl Serialize for Unserializable {
    fn serialize<S: serde::Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
        Err(serde::ser::Error::custom("not serializable"))
    }
}

#[derive(Debug, thiserror::Error)]
enum ScriptError {
    #[error("the script failed")]
    Failed,
    #[error(transparent)]
    Stopped(#[from] TaskStop),
    #[error("the hook failed")]
    Hook,
    #[error("the hook met a conflict")]
    HookConflict,
}

/// What the handler saw: runs, hook calls, and hook failures still to inject.
#[derive(Default)]
struct Seen {
    runs: AtomicU32,
    /// Hook errors to inject that the kind never retries in place.
    hook_failures: Mutex<u32>,
    /// Hook errors to inject that the kind retries automatically (a conflict).
    hook_conflicts: Mutex<u32>,
    /// Hook panics to inject.
    hook_panics: Mutex<u32>,
    /// Finishes whose COMMIT fails with a serialization failure (`PostgreSQL` only).
    commit_conflicts: Mutex<u32>,
    hooks: Mutex<Vec<String>>,
    /// Releases a `BadStateThenWait` handler.
    release: tokio::sync::Notify,
}

/// Takes one of `left`, if any.
fn take(left: &Mutex<u32>) -> bool {
    let mut left = left.lock().unwrap_or_else(PoisonError::into_inner);
    let taken = *left > 0;
    *left = left.saturating_sub(1);
    taken
}

fn inject(left: &Mutex<u32>, count: u32) {
    *left.lock().unwrap_or_else(PoisonError::into_inner) = count;
}

/// The scripted kind, counting `ATTEMPTS` attempts before an automatic failure is final.
struct Scripted<const ATTEMPTS: u32> {
    seen: Arc<Seen>,
}

impl<const ATTEMPTS: u32> TaskKind for Scripted<ATTEMPTS> {
    const KIND: TaskKindName = TaskKindName::new("scripted");
    type Payload = Script;
    type Output = u64;
}

impl<const ATTEMPTS: u32> TaskHandler for Scripted<ATTEMPTS> {
    const LANE: TaskLaneName = WORK;
    const MAX_ATTEMPTS: NonZeroU32 = match NonZeroU32::new(ATTEMPTS) {
        Some(attempts) => attempts,
        None => panic!("a scripted kind makes at least one attempt"),
    };
    type Error = ScriptError;

    async fn run(&self, task: TaskRun<'_, Script>, ctx: &TaskContext) -> Result<u64, ScriptError> {
        self.seen.runs.fetch_add(1, Ordering::SeqCst);
        match task.into_payload() {
            Script::Return(value) => Ok(value),
            Script::Fail => Err(ScriptError::Failed),
            Script::UntilCanceled => {
                for step in 0..1_000 {
                    ctx.progress(TaskProgress {
                        current: step,
                        total: 1_000,
                        ..TaskProgress::default()
                    })
                    .await?;
                    ctx.sleep_or_stop(Duration::from_millis(10)).await?;
                }
                Ok(0)
            }
            Script::BadState => {
                // Ignored on purpose: the attempt fails anyway.
                let _ignored = ctx.save_state(&Unserializable).await;
                Ok(1)
            }
            Script::BadStateThenWait => {
                let _ignored = ctx.save_state(&Unserializable).await;
                self.seen.release.notified().await;
                Ok(1)
            }
            Script::Panic => panic!("the scripted handler panics"),
        }
    }

    fn failure(&self, error: &ScriptError) -> TaskFailure {
        match error {
            ScriptError::Failed | ScriptError::HookConflict => {
                TaskFailure::new(TaskRetryClass::Auto, "script", error)
            }
            ScriptError::Hook | ScriptError::Stopped(_) => {
                TaskFailure::new(TaskRetryClass::Manual, "script", error)
            }
        }
    }

    async fn on_finished_in(
        &self,
        txn: TransactionRef<'_>,
        task: &crate::TaskView,
        end: TaskEnd<'_, u64>,
    ) -> Result<(), ScriptError> {
        // A product row written with the outcome: here the task's own status text.
        txn.execute_sql(&format!(
            "UPDATE aster_forge_tasks SET status_text = 'hooked' WHERE id = {}",
            task.id()
        ))
        .await
        .expect("the hook's write");
        let end = match end {
            TaskEnd::Succeeded(output) => format!("succeeded {output}"),
            TaskEnd::Failed(failure) => format!("failed {}", failure.code()),
            TaskEnd::Canceled => "canceled".to_owned(),
        };
        self.seen
            .hooks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(end);
        assert!(!take(&self.seen.hook_panics), "the hook panics");
        if take(&self.seen.commit_conflicts) {
            // A deferred trigger that fails this transaction's COMMIT with SQLSTATE 40001.
            for statement in [
                "CREATE TEMP TABLE forge_conflict (id BIGINT)",
                "CREATE FUNCTION pg_temp.forge_conflict() RETURNS trigger LANGUAGE plpgsql AS \
                 $$ BEGIN RAISE EXCEPTION 'conflict' USING ERRCODE = '40001'; END $$",
                "CREATE CONSTRAINT TRIGGER forge_conflict_trigger AFTER INSERT ON forge_conflict \
                 DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION pg_temp.forge_conflict()",
                "INSERT INTO forge_conflict VALUES (1)",
            ] {
                txn.execute_sql(statement).await.expect("arm the conflict");
            }
        }
        if take(&self.seen.hook_conflicts) {
            return Err(ScriptError::HookConflict);
        }
        if take(&self.seen.hook_failures) {
            return Err(ScriptError::Hook);
        }
        Ok(())
    }
}

/// A kind that keeps the default attempt count and fails every run, automatically retryable.
struct AlwaysFails {
    seen: Arc<Seen>,
}

impl TaskKind for AlwaysFails {
    const KIND: TaskKindName = TaskKindName::new("fails_once");
    type Payload = ();
    type Output = ();
}

impl TaskHandler for AlwaysFails {
    const LANE: TaskLaneName = WORK;
    type Error = ScriptError;

    fn run(
        &self,
        _: TaskRun<'_, ()>,
        _: &TaskContext,
    ) -> impl Future<Output = Result<(), ScriptError>> + Send {
        self.seen.runs.fetch_add(1, Ordering::SeqCst);
        std::future::ready(Err(ScriptError::Failed))
    }

    fn failure(&self, error: &ScriptError) -> TaskFailure {
        TaskFailure::new(TaskRetryClass::Auto, "script", error)
    }
}

/// The lane's local limit (zero pauses it).
struct Settings(u32);

impl TaskLaneSettings for Settings {
    fn limits(&self, _: TaskLaneName) -> LaneLimits {
        LaneLimits {
            local: self.0,
            cluster: None,
        }
    }

    fn poll(&self) -> PollIntervals {
        PollIntervals {
            interval: Duration::from_secs(1),
            idle_max: Duration::from_secs(1),
        }
    }
}

fn run_config() -> TaskRunConfig {
    TaskRunConfig {
        lease_ttl: LeaseTtl::secs::<60>(),
        heartbeat: Duration::from_secs(10),
        temp_root: std::env::temp_dir().join("aster-forge-tasks-consumers"),
        shutdown: TaskConsumerConfig::default(),
    }
}

/// The queue over `tasks`' store, and its consumers running `Scripted` on one lane.
fn consumer<const ATTEMPTS: u32>(tasks: &Tasks, seen: &Arc<Seen>) -> (TaskQueue, Built) {
    consumer_with::<ATTEMPTS>(tasks, seen, run_config(), Settings(4), None)
}

fn consumer_with<const ATTEMPTS: u32>(
    tasks: &Tasks,
    seen: &Arc<Seen>,
    config: TaskRunConfig,
    settings: Settings,
    metrics: Option<Arc<dyn crate::TaskMetricsRecorder>>,
) -> (TaskQueue, Built) {
    let queue = TaskQueue::new(tasks.store.clone(), NAMESPACE);
    let mut consumers =
        queue
            .consumers(config, settings)
            .lane(WORK)
            .handler(Scripted::<ATTEMPTS> {
                seen: Arc::clone(seen),
            });
    if let Some(metrics) = metrics {
        consumers = consumers.metrics(metrics);
    }
    (queue, consumers.build().expect("consumers"))
}

/// Queues `script` as the scripted kind: every `Scripted<N>` has the same kind and payload, so
/// any consumer of them runs it.
async fn enqueue(tasks: &Tasks, queue: &TaskQueue, script: Script) -> i64 {
    tasks.at(at(0));
    let enqueued = with_transaction(&tasks.db, async |txn| {
        queue
            .enqueue_in(txn, NewTask::<Scripted<1>>::new("Scripted", script))
            .await
    })
    .await
    .expect("enqueue");
    match enqueued {
        crate::Enqueued::Created(task) => task.id(),
        crate::Enqueued::Deduplicated(task) => panic!("{task:?}"),
    }
}

/// Claims at `now`, cancellations and the lane's tasks, and runs every claimed task to its end.
async fn run_due(tasks: &Tasks, consumers: &Built, now: DateTime<Utc>) -> usize {
    tasks.at(now);
    let mut claimed = consumers.cancellations.claim(4).await.expect("claim");
    claimed.extend(consumers.lanes[0].claim(4).await.expect("claim"));
    let count = claimed.len();
    for task in claimed {
        consumers.lanes[0]
            .execute(task, CancellationToken::new())
            .await
            .expect("execute");
    }
    count
}

fn hooks(seen: &Seen) -> Vec<String> {
    seen.hooks
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

/// The output and the hook's write commit with the success; a failure the kind retries runs
/// again, and its final failure runs the hook with the failure.
async fn a_success_commits_with_its_hook(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let seen = Arc::new(Seen::default());
    let (queue, consumer) = consumer::<2>(&tasks, &seen);
    let id = enqueue(&tasks, &queue, Script::Return(7)).await;
    assert_eq!(run_due(&tasks, &consumer, at(1)).await, 1);
    let row = tasks.row(id).await;
    assert_eq!(row.status, "succeeded");
    assert_eq!(row.result_json.as_deref(), Some("7"));
    assert_eq!(row.status_text.as_deref(), Some("hooked"));
    assert_eq!(hooks(&seen), ["succeeded 7"]);

    let failing = enqueue(&tasks, &queue, Script::Fail).await;
    assert_eq!(run_due(&tasks, &consumer, at(2)).await, 1);
    assert_eq!(
        tasks.row(failing).await.status,
        "retry",
        "an automatic retry"
    );
    assert_eq!(
        hooks(&seen).len(),
        1,
        "no hook for an attempt that does not end the task"
    );
    assert_eq!(run_due(&tasks, &consumer, at(1_000)).await, 1);
    let row = tasks.row(failing).await;
    assert_eq!(row.status, "failed");
    assert_eq!(row.error_code.as_deref(), Some("script"));
    assert_eq!(hooks(&seen)[1], "failed script");

    let panicking = enqueue(&tasks, &queue, Script::Panic).await;
    assert_eq!(run_due(&tasks, &consumer, at(1_001)).await, 1);
    let row = tasks.row(panicking).await;
    assert_eq!(
        (row.status.as_str(), row.error_code.as_deref()),
        ("failed", Some("panic")),
        "a panic fails the attempt, manually retryable"
    );
    tasks.close().await;
}

/// A hook error rolls the success back (its write too), counts one attempt and requeues; the
/// next run succeeds. With every finish failing, the task is set aside once the attempts are
/// spent, and its hook never runs again.
async fn a_failed_hook_retries_then_sets_the_task_aside(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let seen = Arc::new(Seen::default());
    let (queue, consumer) = consumer::<2>(&tasks, &seen);
    let id = enqueue(&tasks, &queue, Script::Return(3)).await;
    *seen
        .hook_failures
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = 1;
    assert_eq!(run_due(&tasks, &consumer, at(1)).await, 1);
    let row = tasks.row(id).await;
    assert_eq!(row.status, "retry");
    assert_eq!(row.attempt_count, 1);
    assert_eq!(row.error_code.as_deref(), Some("script"));
    assert_eq!(row.result_json, None, "the success rolled back");
    assert_ne!(
        row.status_text.as_deref(),
        Some("hooked"),
        "so did the hook's write"
    );
    assert_eq!(
        run_due(&tasks, &consumer, at(2)).await,
        0,
        "not before the delay"
    );
    assert_eq!(run_due(&tasks, &consumer, at(100)).await, 1);
    assert_eq!(tasks.row(id).await.status, "succeeded");
    assert_eq!(seen.runs.load(Ordering::SeqCst), 2, "the handler ran again");

    let stuck = enqueue(&tasks, &queue, Script::Return(4)).await;
    *seen
        .hook_failures
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = u32::MAX;
    assert_eq!(run_due(&tasks, &consumer, at(200)).await, 1);
    assert_eq!(run_due(&tasks, &consumer, at(300)).await, 1);
    let row = tasks.row(stuck).await;
    assert_eq!(row.attempt_count, 2);
    assert_eq!(row.quarantined_at, Some(at(300)));
    let hooks_before = hooks(&seen).len();
    assert_eq!(run_due(&tasks, &consumer, at(10_000)).await, 0, "set aside");
    assert_eq!(
        hooks(&seen).len(),
        hooks_before,
        "its hook does not run again"
    );
    let view = queue.find(stuck).await.expect("find").expect("listed");
    assert_eq!(view.quarantined_at(), Some(at(300)));
    tasks.close().await;
}

/// A queued task's cancellation is finished by the consumer without running the handler; a
/// running one stops at its next write and is finished the same way. Both run the hook with
/// the cancellation.
async fn cancellations_finish_through_the_consumer(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let seen = Arc::new(Seen::default());
    let (queue, consumer) = consumer::<1>(&tasks, &seen);
    let queued = enqueue(&tasks, &queue, Script::Return(1)).await;
    let cancel = async |id: i64| {
        with_transaction(&tasks.db, async |txn| queue.cancel_in(txn, id).await)
            .await
            .expect("cancel")
    };
    assert!(matches!(cancel(queued).await, CancelOutcome::Requested(_)));
    assert_eq!(run_due(&tasks, &consumer, at(1)).await, 1);
    assert_eq!(tasks.row(queued).await.status, "canceled");
    assert_eq!(seen.runs.load(Ordering::SeqCst), 0, "the handler never ran");
    assert_eq!(hooks(&seen), ["canceled"]);

    let running = enqueue(&tasks, &queue, Script::UntilCanceled).await;
    tasks.at(at(2));
    let mut claimed = consumer.lanes[0].claim(1).await.expect("claim");
    let task = claimed.pop().expect("claimed");
    let worker = consumer.lanes[0].execute(task, CancellationToken::new());
    let requester = async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(matches!(cancel(running).await, CancelOutcome::Requested(_)));
    };
    let (executed, ()) = tokio::join!(worker, requester);
    executed.expect("execute");
    assert_eq!(tasks.row(running).await.status, "canceled");
    assert_eq!(hooks(&seen)[1], "canceled");
    tasks.close().await;
}

/// A state that does not serialize fails the attempt with code `state`, though the handler
/// ignored the error and returned an output.
async fn a_refused_state_fails_the_attempt(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let seen = Arc::new(Seen::default());
    let (queue, consumer) = consumer::<1>(&tasks, &seen);
    let id = enqueue(&tasks, &queue, Script::BadState).await;
    assert_eq!(run_due(&tasks, &consumer, at(1)).await, 1);
    let row = tasks.row(id).await;
    assert_eq!(
        (
            row.status.as_str(),
            row.error_code.as_deref(),
            row.result_json
        ),
        ("failed", Some("state"), None)
    );
    tasks.close().await;
}

/// A payload that does not decode as the kind's fails the task for good, code `payload`.
async fn an_undecodable_payload_fails_for_good(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let seen = Arc::new(Seen::default());
    let (_, consumer) = consumer::<3>(&tasks, &seen);
    let id = tasks
        .enqueue(
            at(0),
            super::super::enqueue::NewTaskRow {
                payload_json: r#"{"unknown":1}"#.to_owned(),
                ..task("scripted")
            },
        )
        .await
        .row
        .id;
    assert_eq!(run_due(&tasks, &consumer, at(1)).await, 1);
    let row = tasks.row(id).await;
    assert_eq!(
        (row.status.as_str(), row.error_code.as_deref()),
        ("failed", Some("payload"))
    );
    assert_eq!(seen.runs.load(Ordering::SeqCst), 0);
    tasks.close().await;
}

/// A handler on a lane not added, a lane without a handler, a kind added twice and a heartbeat
/// slower than half the lease each refuse to build the consumers.
async fn wiring_mistakes_refuse_to_start(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let queue = TaskQueue::new(tasks.store.clone(), NAMESPACE);
    let seen = Arc::new(Seen::default());
    let handler = || Scripted::<1> {
        seen: Arc::clone(&seen),
    };
    let component = || BackgroundTaskComponent::new("tasks-test");
    let refused = |result: Result<BackgroundTaskComponent, TaskCoreError>| match result {
        Ok(_) => panic!("built"),
        Err(error) => error,
    };
    assert!(matches!(
        refused(
            queue
                .consumers(run_config(), Settings(4))
                .handler(handler())
                .component(component())
        ),
        TaskCoreError::LaneUndeclared { lane: "work", .. }
    ));
    assert!(matches!(
        refused(
            queue
                .consumers(run_config(), Settings(4))
                .lane(WORK)
                .component(component())
        ),
        TaskCoreError::LaneUnused { lane: "work" }
    ));
    assert!(matches!(
        refused(
            queue
                .consumers(run_config(), Settings(4))
                .lane(WORK)
                .handler(handler())
                .handler(handler())
                .component(component())
        ),
        TaskCoreError::KindRegisteredTwice { kind: "scripted" }
    ));
    let slow = TaskRunConfig {
        heartbeat: Duration::from_secs(31),
        ..run_config()
    };
    assert!(matches!(
        refused(
            queue
                .consumers(slow, Settings(4))
                .lane(WORK)
                .handler(handler())
                .component(component())
        ),
        TaskCoreError::HeartbeatTooSlow { .. }
    ));
    assert!(
        queue
            .consumers(run_config(), Settings(4))
            .lane(WORK)
            .handler(handler())
            .component(component())
            .is_ok()
    );
    tasks.close().await;
}

/// A fence in the product's transaction passes while the worker holds the task, refuses once a
/// cancellation was requested (and the context stays stopped), and on `PostgreSQL`, after the
/// session is gone (an outage mid-transaction), reports that it could not confirm.
async fn fences_hold_only_while_the_worker_does(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let fence = async |ctx: &TaskContext| {
        let mut fenced = None;
        // The transaction's own result is not the point: after an outage it fails too.
        let _committed = with_transaction(&tasks.db, async |txn| {
            fenced = Some(ctx.fence_in(txn).await);
            Ok::<_, TaskStoreError>(())
        })
        .await;
        fenced.expect("fenced")
    };
    let context = |claimed: &StoredTask| {
        TaskContext::new(
            tasks.store.clone(),
            NAMESPACE,
            claimed,
            (LeaseTtl::secs::<60>(), Duration::from_secs(10)),
            std::env::temp_dir(),
            CancellationToken::new(),
        )
    };
    let id = tasks.enqueue(at(0), task("render")).await.row.id;
    let claimed = super::enqueue::claim_one(&tasks, at(1), "render").await;
    let ctx = context(&claimed);
    tasks.at(at(2));
    assert_eq!(fence(&ctx).await, Ok(()));
    tasks
        .at(at(3))
        .apply(
            &NAMESPACE,
            id,
            &super::super::apply::TaskChange::RequestCancel,
        )
        .await
        .expect("cancel");
    assert_eq!(fence(&ctx).await, Err(TaskStop::CancellationRequested));
    assert_eq!(ctx.ensure_active(), Err(TaskStop::CancellationRequested));

    #[cfg(feature = "database-container-tests")]
    if matches!(backend, Backend::Postgres) {
        tasks.enqueue(at(0), task("thumbnail")).await;
        let claimed = super::enqueue::claim_one(&tasks, at(4), "thumbnail").await;
        let ctx = context(&claimed);
        let mut fenced = None;
        let _lost = with_transaction(&tasks.db, async |txn| {
            // The session ends under the transaction, as in an outage.
            let _ended = txn
                .execute_sql("SELECT pg_terminate_backend(pg_backend_pid())")
                .await;
            fenced = Some(ctx.fence_in(txn).await);
            Ok::<_, TaskStoreError>(())
        })
        .await;
        assert_eq!(fenced, Some(Err(TaskStop::Unconfirmed)));
        assert_eq!(ctx.ensure_active(), Err(TaskStop::Unconfirmed));
    }
    tasks.close().await;
}

/// `run_due` runs every due task to its end, and a task that fails into a later retry is not
/// run again until it is due.
#[cfg(feature = "test-support")]
async fn run_due_runs_every_due_task(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let seen = Arc::new(Seen::default());
    let queue = TaskQueue::new(tasks.store.clone(), NAMESPACE);
    let done = enqueue(&tasks, &queue, Script::Return(2)).await;
    let retried = enqueue(&tasks, &queue, Script::Fail).await;
    tasks.at(at(1));
    let stats = queue
        .consumers(run_config(), Settings(4))
        .lane(WORK)
        .handler(Scripted::<3> {
            seen: Arc::clone(&seen),
        })
        .run_due()
        .await
        .expect("run due");
    assert_eq!(
        stats,
        crate::DispatchStats {
            claimed: 2,
            succeeded: 1,
            retried: 1,
            ..crate::DispatchStats::default()
        }
    );
    assert_eq!(tasks.row(done).await.status, "succeeded");
    assert_eq!(tasks.row(retried).await.status, "retry");
    tasks.close().await;
}

/// A kind's `MAX_ATTEMPTS` bounds its automatic retries, read from the type without a handler
/// (#830): one that sets three runs three times and then fails for good; one that keeps the
/// default fails after its first run.
async fn max_attempts_bound_the_automatic_retries(backend: Backend) {
    assert_eq!(<Scripted<3> as TaskHandler>::MAX_ATTEMPTS.get(), 3);
    assert_eq!(<AlwaysFails as TaskHandler>::MAX_ATTEMPTS, NonZeroU32::MIN);

    let tasks = Tasks::open(backend).await;
    let seen = Arc::new(Seen::default());
    let (queue, consumer) = consumer::<3>(&tasks, &seen);
    let id = enqueue(&tasks, &queue, Script::Fail).await;
    for (run, now) in [(1, at(1)), (2, at(100_000)), (3, at(1_000_000))] {
        assert_eq!(run_due(&tasks, &consumer, now).await, 1, "run {run}");
        let status = tasks.row(id).await.status;
        let expected = if run < 3 { "retry" } else { "failed" };
        assert_eq!(status, expected, "after run {run}");
    }
    assert_eq!(run_due(&tasks, &consumer, at(10_000_000)).await, 0);
    assert_eq!(seen.runs.load(Ordering::SeqCst), 3, "exactly three runs");

    let seen = Arc::new(Seen::default());
    let consumers = queue
        .consumers(run_config(), Settings(4))
        .lane(WORK)
        .handler(AlwaysFails {
            seen: Arc::clone(&seen),
        })
        .build()
        .expect("consumers");
    tasks.at(at(10_000_001));
    let once = with_transaction(&tasks.db, async |txn| {
        queue
            .enqueue_in(txn, NewTask::<AlwaysFails>::new("Always fails", ()))
            .await
    })
    .await
    .expect("enqueue");
    let crate::Enqueued::Created(once) = once else {
        panic!("{once:?}");
    };
    assert_eq!(run_due(&tasks, &consumers, at(10_000_002)).await, 1);
    assert_eq!(tasks.row(once.id()).await.status, "failed", "one attempt");
    assert_eq!(run_due(&tasks, &consumers, at(20_000_000)).await, 0);
    assert_eq!(seen.runs.load(Ordering::SeqCst), 1);
    tasks.close().await;
}
