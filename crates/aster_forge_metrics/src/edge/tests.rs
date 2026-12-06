use super::FailureEdge;

#[test]
fn a_failure_run_starts_once_and_ends_once() {
    let edge = FailureEdge::default();
    assert!(!edge.recovered(), "a success outside a run is no recovery");
    assert!(edge.failed());
    assert!(!edge.failed());
    assert!(!edge.failed());
    assert!(edge.recovered());
    assert!(!edge.recovered());
    assert!(edge.failed(), "a new run starts again");
}
