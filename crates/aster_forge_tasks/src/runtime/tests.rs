/// The runtime id of test owner `name`: `runtime-`, the hex of `name`'s bytes, zero-padded to 32
/// digits (names up to 16 bytes), so distinct names are distinct ids.
fn owner(name: &str) -> aster_forge_utils::id::RuntimeId {
    let hex: String = name
        .bytes()
        .flat_map(|byte| [byte >> 4, byte & 0x0f])
        .filter_map(|nibble| char::from_digit(u32::from(nibble), 16))
        .collect();
    assert!(hex.len() <= 32, "test owner name too long: {name}");
    aster_forge_utils::id::RuntimeId::parse(&format!("runtime-{hex:0<32}"))
        .expect("a valid runtime id")
}

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use chrono::{DateTime, Utc};
use tokio::sync::{Notify, oneshot};
use tokio_util::sync::CancellationToken;

/// The lease the leased-runtime tests run under.
const TEST_LEASE: aster_forge_utils::reverse_dns::ReverseDns =
    aster_forge_utils::reverse_dns::ReverseDns::new("test.background");

use super::{
    BACKGROUND_TASK_DISPATCH_ERROR_BACKOFF_CAP, BackgroundTaskDispatchBackoff,
    BackgroundTaskDispatchIteration, BackgroundTaskDispatchTrigger, BackgroundTasks, PeriodicTask,
    RecordedTaskHooks, drain_task_handles, effective_jitter_cap, periodic_sleep_duration,
    run_dispatch_worker, run_leased_background_tasks, run_periodic_task,
    run_recorded_task_iteration,
};
use aster_forge_runtime::{
    RuntimeLeaseAcquire, RuntimeLeaseClaim, RuntimeLeaseConfig, RuntimeLeaseFence,
    RuntimeLeaseStore,
};
use aster_forge_utils::time::ManualClock;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TestTaskName {
    Cleanup,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TestOutcome {
    Succeeded,
    Failed(String),
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "The periodic task interval callback receives shared state by reference; this fixture uses unit state."
)]
fn test_interval(_: &()) -> Duration {
    Duration::from_mins(1)
}

#[test]
fn periodic_sleep_duration_is_unchanged_without_jitter() {
    let base = Duration::from_secs(5);
    assert_eq!(periodic_sleep_duration(base, None), base);
}

#[test]
fn periodic_sleep_duration_raises_zero_interval_to_one_second_floor() {
    // A zero interval would hot-spin the runner loop; the scheduled variant would
    // tight-loop against the database. The dispatch worker already enforces the
    // same floor via effective_dispatch_base_interval.
    assert_eq!(
        periodic_sleep_duration(Duration::ZERO, None),
        Duration::from_secs(1)
    );

    // Jitter is derived from the clamped base, so the delay lands in [1s, 1.1s].
    for _ in 0..64 {
        let delay = periodic_sleep_duration(Duration::ZERO, Some(Duration::from_secs(30)));
        assert!(delay >= Duration::from_secs(1));
        assert!(delay <= Duration::from_millis(1_100));
    }

    // Non-zero sub-second intervals are a deliberate choice (e.g. tests) and pass through.
    let tiny = Duration::from_millis(50);
    assert_eq!(periodic_sleep_duration(tiny, None), tiny);
}

#[tokio::test]
async fn drain_task_handles_counts_panics_and_ignores_cancellation() {
    let mut handles = tokio::task::JoinSet::new();
    handles.spawn(async { panic!("worker exploded") });
    handles.spawn(async {});
    let abort_handle = handles.spawn(async { std::future::pending::<()>().await });
    abort_handle.abort();

    // The panicked worker is the only one reported: the aborted worker ends in
    // cancellation, which is the expected outcome after abort_all.
    let panicked = drain_task_handles(&mut handles).await;

    assert_eq!(panicked, 1);
}

#[test]
fn periodic_sleep_duration_caps_jitter_to_ten_percent_of_interval() {
    let base = Duration::from_secs(5);
    let cap = Duration::from_secs(30);

    for _ in 0..64 {
        let delay = periodic_sleep_duration(base, Some(cap));
        assert!(delay >= base);
        assert!(delay <= base + Duration::from_millis(500));
    }
}

#[test]
fn periodic_sleep_duration_uses_requested_cap_when_it_is_smaller() {
    let base = Duration::from_hours(1);
    let cap = Duration::from_secs(30);

    for _ in 0..64 {
        let delay = periodic_sleep_duration(base, Some(cap));
        assert!(delay >= base);
        assert!(delay <= base + cap);
    }
}

#[test]
fn effective_jitter_cap_handles_zero_interval() {
    assert_eq!(
        effective_jitter_cap(Duration::ZERO, Duration::from_secs(30)),
        Duration::ZERO
    );
}

#[tokio::test]
async fn shutdown_only_awaits_each_handle_once() {
    let mut tasks = BackgroundTasks::new();
    tasks.push(async {});

    tasks.shutdown().await;
}

#[tokio::test]
async fn external_shutdown_token_stops_background_worker_before_shutdown_join() {
    let shutdown_token = CancellationToken::new();
    let mut tasks = BackgroundTasks::with_shutdown_token(shutdown_token.clone());
    let (stopped_tx, stopped_rx) = oneshot::channel();

    tasks.push({
        let shutdown_token = shutdown_token.clone();
        async move {
            shutdown_token.cancelled().await;
            let _ = stopped_tx.send(());
        }
    });

    shutdown_token.cancel();
    tokio::time::timeout(Duration::from_millis(50), stopped_rx)
        .await
        .expect("background worker should observe external shutdown")
        .expect("background worker should report shutdown");

    tasks.shutdown().await;
}

#[derive(Clone)]
struct AlwaysAcquireLeaseStore;

#[async_trait::async_trait]
impl RuntimeLeaseStore for AlwaysAcquireLeaseStore {
    type Error = std::convert::Infallible;

    async fn try_acquire(
        &self,
        _claim: RuntimeLeaseClaim<'_>,
    ) -> Result<RuntimeLeaseAcquire, Self::Error> {
        Ok(RuntimeLeaseAcquire::Acquired { generation: 7 })
    }

    async fn renew(&self, _fence: &RuntimeLeaseFence, _ttl: Duration) -> Result<bool, Self::Error> {
        Ok(true)
    }

    async fn release(&self, _fence: &RuntimeLeaseFence) -> Result<(), Self::Error> {
        Ok(())
    }
}

#[tokio::test]
async fn leased_background_tasks_shutdown_stops_owned_worker_group() {
    let shutdown_token = CancellationToken::new();
    let (started_tx, started_rx) = oneshot::channel();
    let (stopped_tx, stopped_rx) = oneshot::channel();
    let started_tx = Arc::new(std::sync::Mutex::new(Some(started_tx)));
    let stopped_tx = Arc::new(std::sync::Mutex::new(Some(stopped_tx)));
    let handle = tokio::spawn(run_leased_background_tasks(
        AlwaysAcquireLeaseStore,
        RuntimeLeaseConfig::new(TEST_LEASE, owner("runtime-a"))
            .ttl(Duration::from_millis(100))
            .renew_interval(Duration::from_millis(10)),
        shutdown_token.clone(),
        move |leased_shutdown_token, fence: RuntimeLeaseFence| {
            assert_eq!(
                fence.generation, 7,
                "the store's generation reaches the workers"
            );
            assert_eq!(fence.owner_id, owner("runtime-a"));
            let mut tasks = BackgroundTasks::with_shutdown_token(leased_shutdown_token.clone());
            let started_tx = started_tx.clone();
            let stopped_tx = stopped_tx.clone();
            tasks.push(async move {
                if let Some(started_tx) = started_tx
                    .lock()
                    .expect("test sender mutex should not be poisoned")
                    .take()
                {
                    let _ = started_tx.send(());
                }
                leased_shutdown_token.cancelled().await;
                if let Some(stopped_tx) = stopped_tx
                    .lock()
                    .expect("test sender mutex should not be poisoned")
                    .take()
                {
                    let _ = stopped_tx.send(());
                }
            });
            tasks
        },
    ));

    tokio::time::timeout(Duration::from_millis(100), started_rx)
        .await
        .expect("leased worker should start")
        .expect("leased worker should report startup");
    shutdown_token.cancel();
    tokio::time::timeout(Duration::from_millis(100), stopped_rx)
        .await
        .expect("leased worker should observe shutdown")
        .expect("leased worker should report shutdown");
    handle.await.expect("lease supervisor should stop cleanly");
}

#[tokio::test]
async fn shutdown_aborts_workers_after_custom_grace() {
    let mut tasks = BackgroundTasks::with_shutdown_token(CancellationToken::new())
        .with_shutdown_grace(Duration::from_millis(1));
    let calls = Arc::new(AtomicUsize::new(0));

    tasks.push({
        let calls = calls.clone();
        async move {
            calls.fetch_add(1, Ordering::SeqCst);
            futures::future::pending::<()>().await;
        }
    });

    tasks.shutdown().await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

/// The wall-clock time the test clocks start at.
fn test_start() -> DateTime<Utc> {
    DateTime::from_timestamp(1_800_000_000, 0).expect("a valid time")
}

fn test_clock() -> aster_forge_db::clock::Clock {
    aster_forge_db::clock::Clock::new(Arc::new(ManualClock::new(test_start())))
}

/// The start and finish come from the injected clock, read before and after the body.
#[tokio::test]
async fn recorded_iteration_records_success() {
    let recorded = Arc::new(AtomicUsize::new(0));
    let clock = ManualClock::new(test_start());
    let body_clock = clock.clone();

    run_recorded_task_iteration(
        TestTaskName::Cleanup,
        "cleanup",
        (),
        &RecordedTaskHooks::new(
            move |()| {
                let clock = body_clock.clone();
                async move {
                    clock.advance(chrono::TimeDelta::seconds(5));
                    TestOutcome::Succeeded
                }
            },
            TestOutcome::Failed,
            {
                let recorded = recorded.clone();
                move |(), name, started_at: DateTime<Utc>, finished_at, outcome| {
                    let recorded = recorded.clone();
                    async move {
                        assert_eq!(name, TestTaskName::Cleanup);
                        assert_eq!(started_at, test_start());
                        assert_eq!(finished_at, test_start() + chrono::TimeDelta::seconds(5));
                        assert_eq!(outcome, TestOutcome::Succeeded);
                        recorded.fetch_add(1, Ordering::SeqCst);
                    }
                }
            },
        ),
        &aster_forge_db::clock::Clock::new(Arc::new(clock)),
        &aster_forge_logging::FailureEdge::new(),
    )
    .await;

    assert_eq!(recorded.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn recorded_iteration_converts_panic_to_failure_outcome() {
    let recorded = Arc::new(AtomicUsize::new(0));

    run_recorded_task_iteration(
        TestTaskName::Cleanup,
        "cleanup",
        (),
        &RecordedTaskHooks::new(
            |()| async {
                panic!("boom");
                #[expect(
                    unreachable_code,
                    reason = "The test intentionally panics to exercise runtime task failure handling."
                )]
                TestOutcome::Succeeded
            },
            TestOutcome::Failed,
            {
                let recorded = recorded.clone();
                move |(), _name, _started_at, _finished_at, outcome| {
                    let recorded = recorded.clone();
                    async move {
                        assert_eq!(outcome, TestOutcome::Failed("boom".to_string()));
                        recorded.fetch_add(1, Ordering::SeqCst);
                    }
                }
            },
        ),
        &test_clock(),
        &aster_forge_logging::FailureEdge::new(),
    )
    .await;

    assert_eq!(recorded.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn pre_cancelled_shutdown_token_skips_periodic_startup_iteration() {
    let shutdown_token = CancellationToken::new();
    let calls = Arc::new(AtomicUsize::new(0));
    shutdown_token.cancel();
    let task_fn = {
        let calls = calls.clone();
        move |()| {
            let calls = calls.clone();
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                TestOutcome::Succeeded
            }
        }
    };

    run_periodic_task(PeriodicTask {
        name: TestTaskName::Cleanup,
        task_name: "cleanup",
        interval_fn: test_interval,
        jitter_cap: None,
        shutdown_token,
        state: (),
        clock: test_clock(),
        hooks: RecordedTaskHooks::new(
            task_fn,
            TestOutcome::Failed,
            |(), _name, _started_at, _finished_at, _outcome| async {},
        ),
    })
    .await;

    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn dispatch_worker_runs_startup_and_wakeup_iterations() {
    #[derive(Clone)]
    struct State {
        notify: Arc<Notify>,
        calls: Arc<AtomicUsize>,
    }

    let shutdown_token = CancellationToken::new();
    let state = State {
        notify: Arc::new(Notify::new()),
        calls: Arc::new(AtomicUsize::new(0)),
    };
    let calls = state.calls.clone();

    let worker = tokio::spawn(run_dispatch_worker(
        "dispatch",
        shutdown_token.clone(),
        state.clone(),
        |_| Duration::from_mins(1),
        |_| Duration::from_mins(2),
        |state: State| async move {
            state.notify.notified().await;
        },
        |state: State, _shutdown| async move {
            state.calls.fetch_add(1, Ordering::SeqCst);
            BackgroundTaskDispatchIteration::idle()
        },
    ));

    while calls.load(Ordering::SeqCst) == 0 {
        tokio::task::yield_now().await;
    }
    state.notify.notify_one();
    while calls.load(Ordering::SeqCst) < 2 {
        tokio::task::yield_now().await;
    }

    shutdown_token.cancel();
    worker.await.expect("dispatch worker should stop cleanly");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[test]
fn background_task_dispatch_zero_base_interval_uses_minimum_delay() {
    let base = Duration::ZERO;
    let max = Duration::from_secs(30);
    let mut backoff = BackgroundTaskDispatchBackoff::new(base, max);

    assert_eq!(backoff.sleep_duration(base, max), Duration::from_secs(1));

    backoff.record_iteration(
        BackgroundTaskDispatchTrigger::Timer,
        BackgroundTaskDispatchIteration::idle(),
        base,
        max,
    );
    assert_eq!(backoff.sleep_duration(base, max), Duration::from_secs(2));
}

#[test]
fn background_task_dispatch_backoff_grows_on_idle_and_caps() {
    let base = Duration::from_secs(5);
    let max = Duration::from_secs(30);
    let mut backoff = BackgroundTaskDispatchBackoff::new(base, max);

    assert_eq!(backoff.sleep_duration(base, max), base);

    backoff.record_iteration(
        BackgroundTaskDispatchTrigger::Timer,
        BackgroundTaskDispatchIteration::idle(),
        base,
        max,
    );
    assert_eq!(backoff.sleep_duration(base, max), Duration::from_secs(10));

    backoff.record_iteration(
        BackgroundTaskDispatchTrigger::Timer,
        BackgroundTaskDispatchIteration::idle(),
        base,
        max,
    );
    assert_eq!(backoff.sleep_duration(base, max), Duration::from_secs(20));

    backoff.record_iteration(
        BackgroundTaskDispatchTrigger::Timer,
        BackgroundTaskDispatchIteration::idle(),
        base,
        max,
    );
    assert_eq!(backoff.sleep_duration(base, max), max);

    backoff.record_iteration(
        BackgroundTaskDispatchTrigger::Timer,
        BackgroundTaskDispatchIteration::idle(),
        base,
        max,
    );
    assert_eq!(backoff.sleep_duration(base, max), max);
}

#[test]
fn background_task_dispatch_backoff_resets_on_wakeup_and_activity() {
    let base = Duration::from_secs(5);
    let max = Duration::from_mins(1);
    let mut backoff = BackgroundTaskDispatchBackoff::new(base, max);

    backoff.record_iteration(
        BackgroundTaskDispatchTrigger::Timer,
        BackgroundTaskDispatchIteration::idle(),
        base,
        max,
    );
    backoff.record_iteration(
        BackgroundTaskDispatchTrigger::Timer,
        BackgroundTaskDispatchIteration::idle(),
        base,
        max,
    );
    assert_eq!(backoff.sleep_duration(base, max), Duration::from_secs(20));

    backoff.record_iteration(
        BackgroundTaskDispatchTrigger::Wakeup,
        BackgroundTaskDispatchIteration::idle(),
        base,
        max,
    );
    assert_eq!(backoff.sleep_duration(base, max), base);

    backoff.record_iteration(
        BackgroundTaskDispatchTrigger::Timer,
        BackgroundTaskDispatchIteration::idle(),
        base,
        max,
    );
    assert_eq!(backoff.sleep_duration(base, max), Duration::from_secs(10));

    backoff.record_iteration(
        BackgroundTaskDispatchTrigger::Timer,
        BackgroundTaskDispatchIteration::active(),
        base,
        max,
    );
    assert_eq!(backoff.sleep_duration(base, max), base);
}

#[test]
fn background_task_dispatch_backoff_never_polls_faster_than_normal_after_error() {
    let base = Duration::from_secs(30);
    let max = Duration::from_mins(2);
    let mut backoff = BackgroundTaskDispatchBackoff::new(base, max);

    backoff.record_iteration(
        BackgroundTaskDispatchTrigger::Timer,
        BackgroundTaskDispatchIteration::failed(),
        base,
        max,
    );
    assert_eq!(backoff.sleep_duration(base, max), base);

    let short_base = Duration::from_secs(1);
    let mut short_backoff = BackgroundTaskDispatchBackoff::new(short_base, max);
    short_backoff.record_iteration(
        BackgroundTaskDispatchTrigger::Timer,
        BackgroundTaskDispatchIteration::failed(),
        short_base,
        max,
    );
    assert_eq!(
        short_backoff.sleep_duration(short_base, max),
        BACKGROUND_TASK_DISPATCH_ERROR_BACKOFF_CAP
    );

    backoff.record_iteration(
        BackgroundTaskDispatchTrigger::Timer,
        BackgroundTaskDispatchIteration::idle(),
        base,
        max,
    );
    assert_eq!(backoff.sleep_duration(base, max), Duration::from_mins(1));
}
