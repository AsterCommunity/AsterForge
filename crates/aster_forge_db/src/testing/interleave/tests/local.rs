//! `Scenario::spawn_local`: futures that are not `Send` go through the same
//! registration, pauses, cancellation and timeouts as `Scenario::spawn`.
//!
//! Every task here holds an `Rc` across its pause point, the way an actix-web
//! handler holds its `HttpRequest`, so none of them would compile with
//! `Scenario::spawn`.

#![expect(
    clippy::future_not_send,
    clippy::unused_result_ok,
    reason = "test code: a panic fails the test"
)]

use super::super::{AbortedFuture, InterleaveError, PausedTask, Scenario, TaskSpawn};
use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;
use tokio::task::LocalSet;

const SHORT: Duration = Duration::from_millis(100);

/// Ordered record of the steps tasks took; `Rc`, so it is not `Send`.
#[derive(Clone, Default)]
struct Log(Rc<RefCell<Vec<&'static str>>>);

impl Log {
    fn push(&self, step: &'static str) {
        self.0.borrow_mut().push(step);
    }

    fn steps(&self) -> Vec<&'static str> {
        self.0.borrow().clone()
    }
}

/// Holds `log` (not `Send`) across the `step` point.
async fn step_through(log: Log, before: &'static str, after: &'static str) {
    log.push(before);
    crate::pause_point!("step");
    log.push(after);
}

/// Yields until `condition` holds, failing with `what` instead of hanging when
/// it never does.
async fn until(what: &str, mut condition: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !condition() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting until {what}"));
}

#[tokio::test]
async fn local_task_pauses_while_other_work_runs_and_finishes_after_release() {
    LocalSet::new()
        .run_until(async {
            let scenario = Scenario::new();
            let step = scenario.arm("step").expect("arm");
            let log = Log::default();

            let a = scenario.spawn_local("a", step_through(log.clone(), "a:read", "a:write"));
            let paused = step.reached().await.expect("a reaches the point");
            assert_eq!(
                (paused.point(), paused.task(), paused.hit()),
                ("step", "a", 1)
            );
            assert_eq!(log.steps(), ["a:read"]);

            // Other work, a local task and a `Send` one, runs while `a` waits.
            let b_log = log.clone();
            scenario
                .spawn_local("b", async move { b_log.push("b") })
                .join()
                .await
                .expect("b runs while a is paused");
            scenario
                .spawn("c", async {})
                .join()
                .await
                .expect("a `Send` task of the same scenario runs too");
            assert!(!a.is_finished(), "a must stay paused until released");

            paused.release();
            a.join().await.expect("a finishes after release");
            assert_eq!(log.steps(), ["a:read", "b", "a:write"]);
            assert_eq!(step.hits(), 1);
        })
        .await;
}

#[tokio::test]
async fn local_and_send_tasks_share_a_point_in_arrival_order() {
    LocalSet::new()
        .run_until(async {
            let scenario = Scenario::new();
            let step = scenario.arm("step").expect("arm");
            let log = Log::default();

            let a = scenario.spawn_local("a", step_through(log.clone(), "a:1", "a:2"));
            let a_paused = step.reached().await.expect("a pauses");
            let b = scenario.spawn("b", async { crate::pause_point!("step") });
            let b_paused = step.reached().await.expect("b pauses");
            assert_eq!(
                [
                    (a_paused.task(), a_paused.hit()),
                    (b_paused.task(), b_paused.hit())
                ],
                [("a", 1), ("b", 2)]
            );
            assert_eq!(
                scenario.shared.lock().paused_tasks(),
                [
                    PausedTask {
                        task: "a".to_owned(),
                        point: "step",
                        hit: 1,
                    },
                    PausedTask {
                        task: "b".to_owned(),
                        point: "step",
                        hit: 2,
                    },
                ]
            );

            b_paused.release();
            b.join().await.expect("b finishes");
            a_paused.release();
            a.join().await.expect("a finishes");
        })
        .await;
}

#[tokio::test]
async fn finished_local_task_stops_counting_as_running() {
    LocalSet::new()
        .run_until(async {
            let scenario = Scenario::new();
            let step = scenario.arm("step").expect("arm");

            let output = scenario
                .spawn_local("a", async { Rc::new(7) })
                .join()
                .await
                .expect("a finishes");
            // The output need not be `Send` either.
            assert_eq!(*output, 7);
            assert!(scenario.shared.lock().tasks.is_empty());
            assert_eq!(
                step.reached().await.expect_err("a has finished"),
                InterleaveError::Unreachable { point: "step" }
            );
        })
        .await;
}

#[tokio::test]
async fn aborting_a_paused_local_task_releases_its_hit() {
    LocalSet::new()
        .run_until(async {
            let scenario = Scenario::new();
            let step = scenario.arm("step").expect("arm");

            let a = scenario.spawn_local("a", step_through(Log::default(), "1", "2"));
            let paused = step.reached().await.expect("a pauses");
            a.abort();
            assert_eq!(
                a.join().await.expect_err("a was aborted"),
                InterleaveError::TaskCancelled {
                    task: "a".to_owned()
                }
            );
            paused.release();
            assert_eq!(
                step.reached().await.expect_err("no task left"),
                InterleaveError::Unreachable { point: "step" }
            );
        })
        .await;
}

#[tokio::test]
async fn dropping_the_local_task_handle_removes_its_task_and_unclaimed_hit() {
    LocalSet::new()
        .run_until(async {
            let scenario = Scenario::new().with_timeout(SHORT);
            let step = scenario.arm("step").expect("arm");

            let a = scenario.spawn_local("a", step_through(Log::default(), "1", "2"));
            until("a registers its hit", || step.hits() == 1).await;
            assert_eq!(scenario.shared.lock().tasks.len(), 1);
            assert_eq!(scenario.shared.lock().paused.len(), 1);
            drop(a);

            until("the aborted task is dropped", || {
                scenario.shared.lock().tasks.is_empty()
            })
            .await;
            {
                let state = scenario.shared.lock();
                assert_eq!(state.paused.len(), 0, "the aborted hit must be removed");
                assert_eq!(
                    state.points.get("step").map(|armed| armed.unclaimed.len()),
                    Some(0),
                    "the unclaimed queue must be empty"
                );
            }
            assert_eq!(
                step.reached().await.expect_err("a was aborted"),
                InterleaveError::Unreachable { point: "step" }
            );
        })
        .await;
}

#[tokio::test]
async fn dropping_the_local_task_handle_before_its_first_poll_leaves_nothing_waiting() {
    LocalSet::new()
        .run_until(async {
            let scenario = Scenario::new().with_timeout(SHORT);
            let step = scenario.arm("step").expect("arm");

            drop(scenario.spawn_local("a", step_through(Log::default(), "1", "2")));
            // The future is dropped with the aborted task, never polled.
            until("the aborted task is dropped", || {
                scenario.shared.lock().tasks.is_empty()
            })
            .await;

            assert_eq!(
                step.reached().await.expect_err("a was aborted"),
                InterleaveError::Unreachable { point: "step" }
            );
            assert_eq!(step.hits(), 0);
        })
        .await;
}

#[tokio::test]
async fn local_join_times_out_naming_the_task_and_drops_it() {
    LocalSet::new()
        .run_until(async {
            let scenario = Scenario::new().with_timeout(SHORT);
            let step = scenario.arm("step").expect("arm");

            let a = scenario.spawn_local("a", step_through(Log::default(), "1", "2"));
            let paused = step.reached().await.expect("a pauses");
            let error = a.join().await.expect_err("a cannot finish while paused");

            assert_eq!(
                error,
                InterleaveError::TaskTimeout {
                    task: "a".to_owned(),
                    timeout: SHORT,
                    paused: vec![PausedTask {
                        task: "a".to_owned(),
                        point: "step",
                        hit: 1,
                    }],
                    spawned: TaskSpawn::Local,
                    future: AbortedFuture::Dropped,
                }
            );
            assert!(scenario.shared.lock().tasks.is_empty());
            assert!(scenario.shared.lock().paused.is_empty());
            drop(paused);
        })
        .await;
}

#[tokio::test]
async fn local_task_joined_outside_its_local_set_reports_the_local_set() {
    let scenario = Scenario::new().with_timeout(SHORT);
    let local = LocalSet::new();
    let a = local
        .run_until(async { scenario.spawn_local("a", async {}) })
        .await;

    // `a` was never polled, and the `LocalSet` does not run while the test
    // joins outside it: the abort cannot drop the future either.
    let error = a
        .join()
        .await
        .expect_err("a cannot run outside its LocalSet");
    assert_eq!(
        error,
        InterleaveError::TaskTimeout {
            task: "a".to_owned(),
            timeout: SHORT,
            paused: Vec::new(),
            spawned: TaskSpawn::Local,
            future: AbortedFuture::NotDropped,
        }
    );
    assert_eq!(
        error.to_string(),
        "task `a` did not finish within 100ms (no task is paused); its future was not \
         dropped after the abort: a poll did not yield, or its `LocalSet` is not running \
         (join a local task inside the `LocalSet`)"
    );
    // Dropping the set drops the future and its registration.
    drop(local);
    assert!(scenario.shared.lock().tasks.is_empty());
}

#[tokio::test]
async fn local_reached_times_out_naming_the_point() {
    LocalSet::new()
        .run_until(async {
            let scenario = Scenario::new().with_timeout(SHORT);
            let never = scenario.arm("never").expect("arm");
            let log = Log::default();
            let wait_log = log.clone();
            let (_tx, rx) = tokio::sync::oneshot::channel::<()>();
            let _a = scenario.spawn_local("a", async move {
                wait_log.push("waiting");
                rx.await.ok();
            });

            assert_eq!(
                never.reached().await.expect_err("nothing reaches `never`"),
                InterleaveError::NotReached {
                    point: "never",
                    timeout: SHORT,
                    paused: Vec::new(),
                }
            );
            assert_eq!(log.steps(), ["waiting"]);
        })
        .await;
}

#[tokio::test]
async fn panic_in_a_local_task_is_reported_and_leaves_another_paused() {
    LocalSet::new()
        .run_until(async {
            let scenario = Scenario::new();
            let step = scenario.arm("step").expect("arm");
            let log = Log::default();

            let a = scenario.spawn_local("a", step_through(log.clone(), "a:1", "a:2"));
            let a_paused = step.reached().await.expect("a pauses");
            let b_log = log.clone();
            let b = scenario.spawn_local("b", async move {
                b_log.push("b");
                panic!("b failed while a was paused");
            });
            assert_eq!(
                b.join().await.expect_err("b panicked"),
                InterleaveError::TaskPanicked {
                    task: "b".to_owned(),
                }
            );
            assert!(!a.is_finished());

            a_paused.release();
            a.join().await.expect("a finishes after b's panic");
            assert_eq!(log.steps(), ["a:1", "b", "a:2"]);
        })
        .await;
}

#[tokio::test]
async fn dropping_the_local_set_cancels_its_paused_task() {
    let scenario = Scenario::new();
    let step = scenario.arm("step").expect("arm");
    let local = LocalSet::new();
    let (a, paused) = local
        .run_until(async {
            let a = scenario.spawn_local("a", step_through(Log::default(), "1", "2"));
            let paused = step.reached().await.expect("a pauses");
            (a, paused)
        })
        .await;
    assert_eq!(scenario.shared.lock().tasks.len(), 1);

    // The paused future goes away with its `LocalSet`, taking its hit with it.
    drop(local);
    {
        let state = scenario.shared.lock();
        assert!(state.tasks.is_empty(), "the dropped task must not count");
        assert!(state.paused.is_empty(), "its hit must be removed");
    }
    paused.release();
    assert_eq!(
        a.join().await.expect_err("the LocalSet dropped a"),
        InterleaveError::TaskCancelled {
            task: "a".to_owned()
        }
    );
}

#[tokio::test]
async fn spawn_local_outside_a_local_set_panics_and_registers_nothing() {
    let scenario = Scenario::new();
    let step = scenario.arm("step").expect("arm");

    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        drop(scenario.spawn_local("a", step_through(Log::default(), "1", "2")));
    }))
    .expect_err("spawn_local needs a LocalSet");
    let message = panic.downcast_ref::<&str>().copied().unwrap_or_default();
    assert!(message.contains("LocalSet"), "{message}");

    assert!(scenario.shared.lock().tasks.is_empty());
    assert_eq!(
        step.reached().await.expect_err("nothing was spawned"),
        InterleaveError::Unreachable { point: "step" }
    );
}

/// An actix test runs its body on actix-rt's `System`, whose runtime is a
/// `LocalSet`: `#[actix_web::test]` and `#[actix_rt::test]` expand to this
/// `block_on`, so products call `spawn_local` there without a `LocalSet` of
/// their own.
#[test]
fn spawn_local_runs_in_an_actix_test_runtime() {
    actix_rt::System::new().block_on(async {
        let scenario = Scenario::new();
        let step = scenario.arm("step").expect("arm");
        let log = Log::default();

        let a = scenario.spawn_local("a", step_through(log.clone(), "a:read", "a:write"));
        let paused = step.reached().await.expect("a pauses");
        log.push("other");
        paused.release();
        a.join().await.expect("a finishes");
        assert_eq!(log.steps(), ["a:read", "other", "a:write"]);
    });
}
