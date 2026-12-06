use std::sync::Barrier;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::FailureEdge;

#[test]
fn the_first_failure_starts_a_run_and_repeats_do_not() {
    let edge = FailureEdge::new();
    assert!(edge.failed(), "the first failure starts a run");
    assert!(!edge.failed(), "a repeat is not a new run");
    assert!(!edge.failed(), "a repeat is not a new run");
}

#[test]
fn the_first_success_after_a_run_recovers_once() {
    let edge = FailureEdge::default();
    assert!(edge.failed());
    assert!(edge.recovered(), "the first success ends the run");
    assert!(!edge.recovered(), "a later success is no recovery");
    assert!(
        edge.failed(),
        "a failure after the recovery starts a new run"
    );
    assert!(edge.recovered());
}

#[test]
fn a_success_outside_a_run_is_no_recovery() {
    let edge = FailureEdge::new();
    assert!(!edge.recovered());
    assert!(!edge.recovered());
    assert!(edge.failed(), "the success left the edge outside a run");
}

#[test]
fn a_static_edge_starts_outside_a_run() {
    static EDGE: FailureEdge = FailureEdge::new();
    assert!(!EDGE.recovered());
    assert!(EDGE.failed());
    assert!(EDGE.recovered());
}

/// Runs `call` on `threads` threads released together and counts the `true` results.
fn count_concurrent(edge: &FailureEdge, threads: usize, call: fn(&FailureEdge) -> bool) -> usize {
    let start = Barrier::new(threads);
    let trues = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                start.wait();
                if call(edge) {
                    trues.fetch_add(1, Ordering::Relaxed);
                }
            });
        }
    });
    trues.into_inner()
}

#[test]
fn concurrent_callers_start_and_end_each_run_exactly_once() {
    const THREADS: usize = 16;
    let edge = FailureEdge::new();
    for run in 0..50 {
        assert_eq!(
            count_concurrent(&edge, THREADS, FailureEdge::failed),
            1,
            "run {run}: exactly one failure starts it"
        );
        assert_eq!(
            count_concurrent(&edge, THREADS, FailureEdge::recovered),
            1,
            "run {run}: exactly one success ends it"
        );
    }
}

#[test]
fn concurrent_failures_and_successes_alternate_starts_and_ends() {
    const THREADS: usize = 16;
    let edge = FailureEdge::new();
    let start = Barrier::new(THREADS);
    let (starts, ends) = (AtomicUsize::new(0), AtomicUsize::new(0));
    std::thread::scope(|scope| {
        for thread in 0..THREADS {
            let (edge, start, starts, ends) = (&edge, &start, &starts, &ends);
            scope.spawn(move || {
                start.wait();
                for call in 0..1_000 {
                    if (thread + call) % 2 == 0 {
                        if edge.failed() {
                            starts.fetch_add(1, Ordering::Relaxed);
                        }
                    } else if edge.recovered() {
                        ends.fetch_add(1, Ordering::Relaxed);
                    }
                }
            });
        }
    });
    let (starts, ends) = (starts.into_inner(), ends.into_inner());
    let still_failing = usize::from(edge.recovered());
    assert_eq!(
        starts,
        ends + still_failing,
        "every run that started ended once, except one still open"
    );
}
