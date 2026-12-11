//! The scenario API: ordering, release, timeouts, scoping and task failures.

use super::super::{AbortedFuture, InterleaveError, PausedTask, Scenario, TaskSpawn};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const SHORT: Duration = Duration::from_millis(100);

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

/// Ordered record of the steps tasks took.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<&'static str>>>);

impl Log {
    fn push(&self, step: &'static str) {
        self.0.lock().expect("log lock").push(step);
    }

    fn steps(&self) -> Vec<&'static str> {
        self.0.lock().expect("log lock").clone()
    }
}

async fn step_through(log: Log, before: &'static str, after: &'static str) {
    log.push(before);
    crate::pause_point!("step");
    log.push(after);
}

#[tokio::test]
async fn paused_task_waits_while_another_runs_to_completion() {
    let scenario = Scenario::new();
    let step = scenario.arm("step").expect("arm");
    let log = Log::default();

    let a = scenario.spawn("a", step_through(log.clone(), "a:read", "a:write"));
    let paused = step.reached().await.expect("a reaches the point");
    assert_eq!(
        (paused.point(), paused.task(), paused.hit()),
        ("step", "a", 1)
    );
    assert_eq!(log.steps(), ["a:read"]);

    let b_log = log.clone();
    scenario
        .spawn("b", async move { b_log.push("b") })
        .join()
        .await
        .expect("b runs while a is paused");
    assert_eq!(log.steps(), ["a:read", "b"]);
    assert!(!a.is_finished(), "a must stay paused until released");

    paused.release();
    a.join().await.expect("a finishes after release");
    assert_eq!(log.steps(), ["a:read", "b", "a:write"]);
    assert_eq!(step.hits(), 1);
}

#[tokio::test]
async fn pass_before_the_point_is_reached_lets_the_hit_through() {
    let scenario = Scenario::new();
    let step = scenario.arm("step").expect("arm");
    let log = Log::default();

    step.pass(1);
    scenario
        .spawn("a", step_through(log.clone(), "a:1", "a:2"))
        .join()
        .await
        .expect("a passes without pausing");
    assert_eq!(log.steps(), ["a:1", "a:2"]);
    assert_eq!(step.hits(), 1);

    // The pass is used up: the next hit pauses again.
    let b = scenario.spawn("b", step_through(log.clone(), "b:1", "b:2"));
    let paused = step.reached().await.expect("b pauses");
    assert_eq!((paused.task(), paused.hit()), ("b", 2));
    paused.release();
    b.join().await.expect("b finishes");
}

#[tokio::test]
async fn pass_lets_another_task_through_while_the_claimed_one_stays_paused() {
    let scenario = Scenario::new();
    let step = scenario.arm("step").expect("arm");
    let log = Log::default();

    let a = scenario.spawn("a", step_through(log.clone(), "a:1", "a:2"));
    let a_paused = step.reached().await.expect("a pauses");

    // Whether b is already waiting or not there yet, one pass lets it through.
    let b = scenario.spawn("b", step_through(log.clone(), "b:1", "b:2"));
    step.pass(1);
    b.join().await.expect("b passes");
    assert!(!a.is_finished());
    assert_eq!(step.hits(), 2);

    a_paused.release();
    a.join().await.expect("a finishes");
    assert_eq!(log.steps(), ["a:1", "b:1", "b:2", "a:2"]);
}

#[tokio::test]
async fn dropping_the_paused_guard_releases_the_task() {
    let scenario = Scenario::new();
    let step = scenario.arm("step").expect("arm");
    let a = scenario.spawn("a", step_through(Log::default(), "1", "2"));

    drop(step.reached().await.expect("a pauses"));

    a.join()
        .await
        .expect("a finishes once its guard is dropped");
}

#[tokio::test]
async fn each_hit_of_a_point_pauses_in_arrival_order() {
    let scenario = Scenario::new();
    let step = scenario.arm("step").expect("arm");
    let log = Log::default();

    let loop_log = log.clone();
    let a = scenario.spawn("a", async move {
        for round in ["round 1", "round 2", "round 3"] {
            crate::pause_point!("step");
            loop_log.push(round);
        }
    });

    for (expected_hit, done) in [
        (1, &[][..]),
        (2, &["round 1"][..]),
        (3, &["round 1", "round 2"][..]),
    ] {
        let paused = step.reached().await.expect("a pauses at each round");
        assert_eq!(paused.hit(), expected_hit);
        assert_eq!(log.steps(), done);
        paused.release();
    }
    a.join().await.expect("a finishes");
    assert_eq!(log.steps(), ["round 1", "round 2", "round 3"]);
    assert_eq!(step.hits(), 3);
}

#[tokio::test]
async fn several_tasks_and_points_follow_the_release_order() {
    let scenario = Scenario::new();
    let outer = scenario.arm("outer").expect("arm outer");
    let inner = scenario.arm("inner").expect("arm inner");
    let b_step = scenario.arm("b.step").expect("arm b.step");
    let log = Log::default();

    let a_log = log.clone();
    let a = scenario.spawn("a", async move {
        crate::pause_point!("outer");
        a_log.push("a:outer");
        // A point reached in a nested future still belongs to the scenario.
        let nested = async {
            crate::pause_point!("inner");
            a_log.push("a:inner");
        };
        tokio::join!(nested, async { a_log.push("a:sibling") });
    });
    let b_log = log.clone();
    let b = scenario.spawn("b", async move {
        crate::pause_point!("b.step");
        b_log.push("b");
    });

    let a_outer = outer.reached().await.expect("a at outer");
    let b_paused = b_step.reached().await.expect("b at b.step");
    assert_eq!(log.steps(), Vec::<&str>::new());

    a_outer.release();
    let a_inner = inner.reached().await.expect("a at inner");
    assert_eq!(a_inner.task(), "a");
    // `join!` polled the sibling while the nested future was paused.
    assert_eq!(log.steps(), ["a:outer", "a:sibling"]);

    b_paused.release();
    b.join().await.expect("b finishes");
    a_inner.release();
    a.join().await.expect("a finishes");
    assert_eq!(log.steps(), ["a:outer", "a:sibling", "b", "a:inner"]);
}

#[tokio::test]
async fn reached_times_out_naming_the_point_and_the_paused_tasks() {
    let scenario = Scenario::new().with_timeout(SHORT);
    let other = scenario.arm("other").expect("arm other");
    let never = scenario.arm("never").expect("arm never");
    let _a = scenario.spawn("a", async { crate::pause_point!("other") });
    let a_paused = other.reached().await.expect("a pauses at other");

    let error = never.reached().await.expect_err("nothing reaches `never`");

    assert_eq!(
        error,
        InterleaveError::NotReached {
            point: "never",
            timeout: SHORT,
            paused: vec![PausedTask {
                task: "a".to_owned(),
                point: "other",
                hit: 1,
            }],
        }
    );
    assert_eq!(
        error.to_string(),
        "pause point `never` was not reached within 100ms \
         (task `a` paused at `other` (hit 1))"
    );
    drop(a_paused);
}

#[tokio::test]
async fn armed_point_never_hit_fails_fast_once_no_task_runs() {
    let scenario = Scenario::new();
    let step = scenario.arm("step").expect("arm");

    assert_eq!(
        step.reached().await.expect_err("no task was spawned"),
        InterleaveError::Unreachable { point: "step" }
    );

    scenario
        .spawn("a", async {})
        .join()
        .await
        .expect("a never reaches the point");
    let error = step.reached().await.expect_err("a has finished");
    assert_eq!(error, InterleaveError::Unreachable { point: "step" });
    assert_eq!(
        error.to_string(),
        "pause point `step` cannot be reached: no scenario task is running"
    );
    assert_eq!(step.hits(), 0);
}

#[tokio::test]
async fn unarmed_point_is_a_no_op_inside_and_outside_a_scenario() {
    let scenario = Scenario::new().with_timeout(SHORT);
    let _armed_elsewhere = scenario.arm("armed").expect("arm");

    // Not armed in this scenario.
    scenario
        .spawn("a", async { crate::pause_point!("unarmed") })
        .join()
        .await
        .expect("an unarmed point does not pause");
    // Armed, but this task belongs to no scenario.
    crate::pause_point!("armed");
    tokio::spawn(async { crate::pause_point!("armed") })
        .await
        .expect("a task outside the scenario does not pause");
}

#[tokio::test]
async fn task_spawned_by_the_operation_does_not_inherit_the_scenario() {
    let scenario = Scenario::new();
    let step = scenario.arm("step").expect("arm");

    scenario
        .spawn("a", async {
            tokio::spawn(async { crate::pause_point!("step") })
                .await
                .expect("inner task");
        })
        .join()
        .await
        .expect("the inner task's point is a no-op");
    assert_eq!(step.hits(), 0);
}

#[tokio::test]
async fn arming_an_armed_point_is_rejected_and_rearming_restarts_numbering() {
    let scenario = Scenario::new();
    let first = scenario.arm("step").expect("arm");
    assert_eq!(
        scenario.arm("step").expect_err("already armed"),
        InterleaveError::AlreadyArmed { point: "step" }
    );

    let a = scenario.spawn("a", step_through(Log::default(), "1", "2"));
    first.reached().await.expect("a pauses").release();
    a.join().await.expect("a finishes");
    assert_eq!(first.hits(), 1);
    first.disarm();

    let second = scenario.arm("step").expect("re-arm after disarm");
    // The stale handle no longer controls the point.
    first.disarm();
    first.pass(5);
    assert_eq!(first.hits(), 0);
    assert_eq!(
        first.reached().await.expect_err("stale handle"),
        InterleaveError::NotArmed { point: "step" }
    );

    let b = scenario.spawn("b", step_through(Log::default(), "1", "2"));
    let paused = second.reached().await.expect("b pauses at the new arming");
    assert_eq!((paused.task(), paused.hit()), ("b", 1));
    paused.release();
    b.join().await.expect("b finishes");

    drop(second);
    let third = scenario.arm("step").expect("re-arm after drop");
    assert_eq!(third.hits(), 0);
}

#[tokio::test]
async fn disarm_releases_unclaimed_hits_and_keeps_claimed_ones() {
    let scenario = Scenario::new();
    let step = scenario.arm("step").expect("arm");
    let log = Log::default();

    let a = scenario.spawn("a", step_through(log.clone(), "a:1", "a:2"));
    let a_paused = step.reached().await.expect("a pauses");
    let b = scenario.spawn("b", step_through(log.clone(), "b:1", "b:2"));

    // b may be waiting unclaimed or not there yet; either way it continues.
    step.disarm();
    b.join().await.expect("b is released by disarm");
    assert!(!a.is_finished(), "the claimed hit stays paused");

    a_paused.release();
    a.join().await.expect("a finishes");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scenarios_running_in_parallel_do_not_interfere() {
    let first = Scenario::new();
    let second = Scenario::new();
    let first_step = first.arm("step").expect("arm in first");
    let second_step = second.arm("step").expect("arm in second");
    let unarmed = Scenario::new();

    let a = first.spawn("first:a", step_through(Log::default(), "1", "2"));
    let b = second.spawn("second:b", step_through(Log::default(), "1", "2"));
    let a_paused = first_step.reached().await.expect("first pauses its task");
    let b_paused = second_step.reached().await.expect("second pauses its task");
    assert_eq!(a_paused.task(), "first:a");
    assert_eq!(b_paused.task(), "second:b");

    // A scenario that did not arm the point runs straight through it.
    unarmed
        .spawn("third:c", step_through(Log::default(), "1", "2"))
        .join()
        .await
        .expect("third is unaffected by the others' arming");

    // Releasing one scenario's task leaves the other's paused.
    b_paused.release();
    b.join().await.expect("second finishes");
    assert!(!a.is_finished());
    assert_eq!((first_step.hits(), second_step.hits()), (1, 1));
    a_paused.release();
    a.join().await.expect("first finishes");
}

#[tokio::test]
async fn aborting_a_paused_task_releases_its_hit_without_deadlock() {
    let scenario = Scenario::new();
    let step = scenario.arm("step").expect("arm");

    let a = scenario.spawn("a", step_through(Log::default(), "1", "2"));
    let paused = step.reached().await.expect("a pauses");
    a.abort();
    assert_eq!(
        a.join().await.expect_err("a was aborted"),
        InterleaveError::TaskCancelled {
            task: "a".to_owned()
        }
    );
    // Releasing the hit of a cancelled task is a no-op.
    paused.release();
    assert_eq!(
        step.reached().await.expect_err("no task left"),
        InterleaveError::Unreachable { point: "step" }
    );
}

#[tokio::test]
async fn dropping_the_task_handle_before_its_first_poll_leaves_nothing_waiting() {
    let scenario = Scenario::new().with_timeout(SHORT);
    let step = scenario.arm("step").expect("arm");

    // The current-thread runtime has not polled `a` yet: it never hits.
    drop(scenario.spawn("a", step_through(Log::default(), "1", "2")));

    assert_eq!(
        step.reached().await.expect_err("a was aborted"),
        InterleaveError::Unreachable { point: "step" }
    );
    assert_eq!(step.hits(), 0);
}

#[tokio::test]
async fn dropping_the_task_handle_removes_its_unclaimed_hit() {
    let scenario = Scenario::new().with_timeout(SHORT);
    let step = scenario.arm("step").expect("arm");

    let a = scenario.spawn("a", step_through(Log::default(), "1", "2"));
    // Let `a` run until its hit is registered, without claiming it.
    until("a registers its hit", || step.hits() == 1).await;
    assert_eq!(scenario.shared.lock().paused.len(), 1);
    drop(a);

    // Check the cleanup itself first: `reached()` skips cancelled hits and
    // would hide a hit left behind.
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
}

#[tokio::test]
async fn aborted_task_does_not_use_up_a_pass_meant_for_a_live_task() {
    let scenario = Scenario::new();
    let step = scenario.arm("step").expect("arm");

    let a = scenario.spawn("a", step_through(Log::default(), "1", "2"));
    until("a registers its hit", || step.hits() == 1).await;
    // The abort lands only when the runtime next polls `a`, which cannot
    // happen before `pass` runs: the test does not yield in between.
    a.abort();
    step.pass(1);

    scenario
        .spawn("b", step_through(Log::default(), "1", "2"))
        .join()
        .await
        .expect("the pass lets b through");
    assert_eq!(step.hits(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hit_reached_inside_the_aborted_poll_does_not_use_up_a_pass() {
    let scenario = Scenario::new();
    let step = scenario.arm("step").expect("arm");
    step.pass(1);
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (resume_tx, resume_rx) = std::sync::mpsc::channel::<()>();

    // `a` blocks inside one poll, is aborted there, and then reaches the point
    // within that same poll, before the abort can take effect.
    let a = scenario.spawn("a", async move {
        started_tx.send(()).expect("signal start");
        resume_rx.recv().expect("resume signal");
        crate::pause_point!("step");
    });
    started_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("a starts");
    a.abort();
    resume_tx.send(()).expect("resume a");
    until("a reaches the point", || step.hits() == 1).await;

    scenario
        .spawn("b", step_through(Log::default(), "1", "2"))
        .join()
        .await
        .expect("the pass is still there for b");
    assert_eq!(
        a.join().await.expect_err("a was aborted"),
        InterleaveError::TaskCancelled {
            task: "a".to_owned()
        }
    );
}

#[tokio::test]
async fn join_times_out_naming_the_task_and_where_it_waits() {
    let scenario = Scenario::new().with_timeout(SHORT);
    let step = scenario.arm("step").expect("arm");

    let a = scenario.spawn("a", step_through(Log::default(), "1", "2"));
    let paused = step.reached().await.expect("a pauses");
    let error = a.join().await.expect_err("a cannot finish while paused");
    // `join` reported `AbortedFuture::Dropped`, so the aborted future is gone.
    assert_eq!(scenario.shared.lock().tasks.len(), 0);
    assert_eq!(scenario.shared.lock().paused.len(), 0);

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
            spawned: TaskSpawn::Runtime,
            future: AbortedFuture::Dropped,
        }
    );
    assert_eq!(
        error.to_string(),
        "task `a` did not finish within 100ms (task `a` paused at `step` (hit 1))"
    );
    // The timed-out task was aborted, so the point cannot be reached again.
    drop(paused);
    assert_eq!(
        step.reached().await.expect_err("a was aborted"),
        InterleaveError::Unreachable { point: "step" }
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn join_reports_a_task_that_does_not_yield_to_the_abort() {
    let scenario = Scenario::new().with_timeout(SHORT);
    // Blocks one worker thread past both timeout windows without yielding,
    // so the abort cannot take effect in time.
    let a = scenario.spawn("a", async { std::thread::sleep(SHORT * 4) });

    let error = a.join().await.expect_err("a cannot finish in time");

    assert_eq!(
        error,
        InterleaveError::TaskTimeout {
            task: "a".to_owned(),
            timeout: SHORT,
            paused: Vec::new(),
            spawned: TaskSpawn::Runtime,
            future: AbortedFuture::NotDropped,
        }
    );
    assert_eq!(
        error.to_string(),
        "task `a` did not finish within 100ms (no task is paused); \
         its future was still running after the abort"
    );
}

#[tokio::test]
async fn panic_in_one_task_leaves_another_paused_until_released() {
    let scenario = Scenario::new();
    let step = scenario.arm("step").expect("arm");
    let log = Log::default();

    let a = scenario.spawn("a", step_through(log.clone(), "a:1", "a:2"));
    let a_paused = step.reached().await.expect("a pauses");

    let b = scenario.spawn("b", async {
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
    assert_eq!(log.steps(), ["a:1", "a:2"]);
}

#[tokio::test]
async fn panic_after_release_is_reported_without_its_payload() {
    let scenario = Scenario::new();
    let step = scenario.arm("step").expect("arm");

    let a = scenario.spawn("a", async {
        crate::pause_point!("step");
        let reason = String::from("formatted panic after the pause");
        panic!("{reason}");
    });
    step.reached().await.expect("a pauses").release();

    let error = a.join().await.expect_err("a panicked");
    // The panic hook printed the message; the error names only the task.
    assert_eq!(error.to_string(), "task `a` panicked");
    assert_eq!(
        step.reached().await.expect_err("a has finished"),
        InterleaveError::Unreachable { point: "step" }
    );
}
