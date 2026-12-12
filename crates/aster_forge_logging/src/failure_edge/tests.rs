use std::sync::Barrier;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::{FailureEdge, FailureRun, Recovery};

#[test]
fn the_first_failure_starts_a_run_and_repeats_do_not() {
    let edge = FailureEdge::new();
    assert_eq!(
        edge.failed(),
        FailureRun::Started,
        "the first failure starts a run"
    );
    assert_eq!(
        edge.failed(),
        FailureRun::Continued,
        "a repeat is not a new run"
    );
    assert_eq!(
        edge.failed(),
        FailureRun::Continued,
        "a repeat is not a new run"
    );
}

#[test]
fn the_first_success_after_a_run_recovers_once() {
    let edge = FailureEdge::default();
    assert_eq!(edge.failed(), FailureRun::Started);
    assert_eq!(
        edge.recovered(),
        Recovery::RunEnded,
        "the first success ends the run"
    );
    assert_eq!(
        edge.recovered(),
        Recovery::Unchanged,
        "a later success is no recovery"
    );
    assert_eq!(
        edge.failed(),
        FailureRun::Started,
        "a failure after the recovery starts a new run"
    );
    assert_eq!(edge.recovered(), Recovery::RunEnded);
}

#[test]
fn a_success_outside_a_run_is_no_recovery() {
    let edge = FailureEdge::new();
    assert_eq!(edge.recovered(), Recovery::Unchanged);
    assert_eq!(edge.recovered(), Recovery::Unchanged);
    assert_eq!(
        edge.failed(),
        FailureRun::Started,
        "the success left the edge outside a run"
    );
}

#[test]
fn a_static_edge_starts_outside_a_run() {
    static EDGE: FailureEdge = FailureEdge::new();
    assert_eq!(EDGE.recovered(), Recovery::Unchanged);
    assert_eq!(EDGE.failed(), FailureRun::Started);
    assert_eq!(EDGE.recovered(), Recovery::RunEnded);
}

/// Runs `call` on `threads` threads released together and counts the calls that report an edge.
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
            count_concurrent(&edge, THREADS, |edge| edge.failed() == FailureRun::Started),
            1,
            "run {run}: exactly one failure starts it"
        );
        assert_eq!(
            count_concurrent(&edge, THREADS, |edge| edge.recovered()
                == Recovery::RunEnded),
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
                        if edge.failed() == FailureRun::Started {
                            starts.fetch_add(1, Ordering::Relaxed);
                        }
                    } else if edge.recovered() == Recovery::RunEnded {
                        ends.fetch_add(1, Ordering::Relaxed);
                    }
                }
            });
        }
    });
    let (starts, ends) = (starts.into_inner(), ends.into_inner());
    let still_failing = usize::from(edge.recovered() == Recovery::RunEnded);
    assert_eq!(
        starts,
        ends + still_failing,
        "every run that started ended once, except one still open"
    );
}
