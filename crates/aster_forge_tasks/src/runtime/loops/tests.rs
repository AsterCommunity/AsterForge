#![expect(
    clippy::let_underscore_must_use,
    reason = "test code: a panic fails the test"
)]
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use chrono::{DateTime, Utc};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::{
    BackgroundTasks, PeriodicTask, RecordedTaskHooks, drain_task_handles, effective_jitter_cap,
    periodic_sleep_duration, run_periodic_task, run_recorded_task_iteration,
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
    // same floor via the consumer backoff's base interval.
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
    let logs = aster_forge_logging::test_support::CapturedLogs::new();
    let panicked = logs.capture_future(drain_task_handles(&mut handles)).await;

    assert_eq!(panicked, 1);
    // The payload may be a product's text: only DEBUG carries it, escaped; ERROR has the kind.
    let events = logs.events();
    let error = events
        .iter()
        .find(|event| event.message == "background task worker panicked")
        .expect("the panic is reported");
    assert_eq!(error.level, aster_forge_logging::Level::Error);
    assert_eq!(error.field("error_kind"), Some("panic"));
    assert!(error.field("task_id").is_some());
    assert!(
        error
            .fields
            .iter()
            .all(|(_, value)| !value.contains("worker exploded")),
        "{error:?}"
    );
    let payload = events
        .iter()
        .find(|event| event.message == "background task worker panic payload")
        .expect("the payload is logged at DEBUG");
    assert_eq!(payload.level, aster_forge_logging::Level::Debug);
    assert!(payload.field("error").unwrap().contains("worker exploded"));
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

/// Also run inside `tokio::spawn`: with `Send` and `Sync` parts the runner is a `Send` future, as
/// a product's `BackgroundTasks::push` needs (#688); it does not compile otherwise.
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

    tokio::spawn(run_periodic_task(PeriodicTask {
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
    }))
    .await
    .expect("the task");

    assert_eq!(calls.load(Ordering::SeqCst), 0);
}
