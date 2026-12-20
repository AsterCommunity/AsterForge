use super::{TakeoverGate, TakeoverGuard};
use std::sync::Arc;

#[tokio::test]
async fn decide_returns_true_without_waiting_after_takeover() {
    let gate = Arc::new(TakeoverGate::new());
    gate.mark_taken_over();
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(1), gate.decide())
            .await
            .is_ok_and(|decided| decided),
        "a taken-over gate runs the product stop hook"
    );
}

#[tokio::test]
async fn decide_returns_false_without_waiting_after_no_service() {
    let gate = Arc::new(TakeoverGate::new());
    gate.mark_no_service();
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(1), gate.decide())
            .await
            .is_ok_and(|decided| !decided),
        "a cancelled startup skips the product stop hook"
    );
}

#[tokio::test]
async fn waiting_decisions_wake_when_the_runtime_takes_over() {
    let gate = Arc::new(TakeoverGate::new());
    let waiters: Vec<_> = (0..3)
        .map(|_| {
            let gate = Arc::clone(&gate);
            tokio::spawn(async move { gate.decide().await })
        })
        .collect();
    // Let every waiter register for the notification before the decision lands.
    tokio::task::yield_now().await;
    gate.mark_taken_over();
    for waiter in waiters {
        let decided = tokio::time::timeout(std::time::Duration::from_secs(1), waiter)
            .await
            .expect("every waiter wakes on the takeover")
            .expect("the worker join should succeed");
        assert!(
            decided,
            "a takeover wakes every waiter into running the hook"
        );
    }
}

#[tokio::test]
async fn waiting_decisions_wake_when_startup_is_cancelled() {
    let gate = Arc::new(TakeoverGate::new());
    let waiter = {
        let gate = Arc::clone(&gate);
        tokio::spawn(async move { gate.decide().await })
    };
    tokio::task::yield_now().await;
    gate.mark_no_service();
    let decided = tokio::time::timeout(std::time::Duration::from_secs(1), waiter)
        .await
        .expect("the waiter wakes on the cancellation")
        .expect("the worker join should succeed");
    assert!(
        !decided,
        "a cancelled startup wakes the waiter into skipping the hook"
    );
}

#[tokio::test]
async fn a_decision_made_before_the_waiter_registers_is_not_missed() {
    let gate = Arc::new(TakeoverGate::new());
    // Decide first, only then spawn the waiter: the waiter must observe the state on its
    // first load instead of blocking forever on a notification it never registered for.
    gate.mark_taken_over();
    let waiter = {
        let gate = Arc::clone(&gate);
        tokio::spawn(async move { gate.decide().await })
    };
    let decided = tokio::time::timeout(std::time::Duration::from_secs(1), waiter)
        .await
        .expect("the pre-registered decision is observed immediately")
        .expect("the worker join should succeed");
    assert!(decided);
}

#[tokio::test]
async fn dropping_the_guard_abandons_an_undecided_gate_and_wakes_waiters_into_skipping() {
    let gate = Arc::new(TakeoverGate::new());
    let waiter = {
        let gate = Arc::clone(&gate);
        tokio::spawn(async move { gate.decide().await })
    };
    tokio::task::yield_now().await;
    drop(TakeoverGuard::new(Arc::clone(&gate)));
    let decided = tokio::time::timeout(std::time::Duration::from_secs(1), waiter)
        .await
        .expect("the waiter wakes when the run future is dropped")
        .expect("the worker join should succeed");
    assert!(!decided, "an abandoned gate skips the product stop hook");
}

#[tokio::test]
async fn dropping_the_guard_after_a_decision_keeps_the_decision() {
    let gate = Arc::new(TakeoverGate::new());
    gate.mark_taken_over();
    drop(TakeoverGuard::new(Arc::clone(&gate)));
    assert!(
        gate.decide().await,
        "a decision already made survives the guard being dropped"
    );
}

#[test]
fn the_signal_and_abort_claims_are_one_atomic_decision() {
    // Whichever claim lands first owns the handler: a signal recorded first prevents the
    // abort, and an abort claimed first prevents the handler from starting a stop hook.
    let signaled = TakeoverGate::new();
    assert!(signaled.note_signal(), "the handler claims an idle handler");
    assert!(
        !signaled.claim_abort(),
        "the runtime must not abort a handler that already saw a signal"
    );

    let aborted = TakeoverGate::new();
    assert!(aborted.claim_abort(), "the runtime claims an idle handler");
    assert!(
        !aborted.note_signal(),
        "a handler that lost the race must not start a stop hook"
    );
}
