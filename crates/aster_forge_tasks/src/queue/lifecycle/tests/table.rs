//! The module documentation's transition table, row by row.

#![expect(
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test, and each scenario reads top to bottom"
)]

use super::*;

fn processing() -> TaskState {
    TaskState {
        phase: TaskPhase::Processing {
            lease_expires_at: at(60),
        },
        token: token(3),
        attempts: 1,
        set_aside: TaskSetAside::No,
    }
}

fn canceling() -> TaskState {
    TaskState {
        phase: TaskPhase::Canceling {
            lease_expires_at: at(60),
        },
        ..processing()
    }
}

fn queued(phase: TaskPhase) -> TaskState {
    TaskState {
        phase,
        ..processing()
    }
}

fn applied(transition: TaskTransition) -> (TaskState, TaskEffects) {
    match transition {
        TaskTransition::Applied { state, effects } => (state, effects),
        other => panic!("not applied: {other:?}"),
    }
}

fn refused(transition: TaskTransition) -> TaskRefusal {
    match transition {
        TaskTransition::Refused(refusal) => refusal,
        other => panic!("not refused: {other:?}"),
    }
}

const CLAIM: TaskEvent = TaskEvent::Claim { lease_ttl: LEASE };

#[test]
fn claim() {
    let due = queued(TaskPhase::Retry { due: at(0) });
    let (state, effects) = applied(due.next(&CLAIM, at(0)));
    assert_eq!(
        state,
        TaskState {
            phase: TaskPhase::Processing {
                lease_expires_at: at(60)
            },
            token: token(4),
            attempts: 1,
            set_aside: TaskSetAside::No,
        }
    );
    assert_eq!(effects.lease, TaskLeaseEffect::Taken);
    assert_eq!(refused(due.next(&CLAIM, at(-1))), TaskRefusal::NotDue);

    // A lease that has not ended keeps the task; one that ended lets it be reclaimed.
    assert_eq!(
        refused(processing().next(&CLAIM, at(59))),
        TaskRefusal::Leased
    );
    let (state, _) = applied(processing().next(&CLAIM, at(60)));
    assert_eq!(state.token, token(4));
    assert_eq!(
        state.phase,
        TaskPhase::Processing {
            lease_expires_at: at(120)
        }
    );
    let (state, _) = applied(canceling().next(&CLAIM, at(60)));
    assert!(matches!(state.phase, TaskPhase::Canceling { .. }));

    let finished = queued(TaskPhase::Succeeded { finished_at: at(0) });
    assert_eq!(refused(finished.next(&CLAIM, at(0))), TaskRefusal::Finished);
}

#[test]
fn renewal() {
    let heartbeat = TaskEvent::Heartbeat {
        token: token(3),
        lease_ttl: LEASE,
    };
    let progress = TaskEvent::Progress {
        token: token(3),
        lease_ttl: LEASE,
    };
    for event in [heartbeat, progress] {
        let (state, effects) = applied(processing().next(&event, at(30)));
        assert_eq!(state.phase.lease_expires_at(), Some(at(90)));
        assert_eq!(effects.lease, TaskLeaseEffect::Renewed);
    }
    // A handler that has not stopped after a cancellation keeps its lease; it records nothing.
    let (state, effects) = applied(canceling().next(&heartbeat, at(30)));
    assert_eq!(
        state.phase,
        TaskPhase::Canceling {
            lease_expires_at: at(90)
        }
    );
    assert_eq!(effects.lease, TaskLeaseEffect::Renewed);
    assert_eq!(
        refused(canceling().next(&progress, at(30))),
        TaskRefusal::CancellationRequested
    );
    let old_token = TaskEvent::Heartbeat {
        token: token(2),
        lease_ttl: LEASE,
    };
    assert_eq!(
        refused(processing().next(&old_token, at(30))),
        TaskRefusal::Stale
    );
}

#[test]
fn outcomes() {
    let (state, effects) =
        applied(processing().next(&TaskEvent::Succeed { token: token(3) }, at(5)));
    assert_eq!(state.phase, TaskPhase::Succeeded { finished_at: at(5) });
    assert_eq!(effects.outcome, Some(TaskOutcome::Succeeded));
    assert_eq!(
        refused(canceling().next(&TaskEvent::Succeed { token: token(3) }, at(5))),
        TaskRefusal::CancellationRequested
    );

    let fail = |class, budget| TaskEvent::Fail {
        token: token(3),
        class,
        max_attempts: max(budget),
        retry_delay: Duration::from_secs(30),
    };
    // Attempt 2 of 3: retried in 30 seconds.
    let (state, effects) = applied(processing().next(&fail(TaskRetryClass::Auto, 3), at(5)));
    assert_eq!(state.phase, TaskPhase::Retry { due: at(35) });
    assert_eq!(state.attempts, 2);
    assert_eq!(effects.notify, TaskNotify::Consumers);
    // Attempt 2 of 2: the budget is spent; an automatic class still allows a manual retry.
    let (state, effects) = applied(processing().next(&fail(TaskRetryClass::Auto, 2), at(5)));
    assert_eq!(
        state.phase,
        TaskPhase::Failed {
            finished_at: at(5),
            retry: TaskFailureRetry::Manual
        }
    );
    assert_eq!(effects.outcome, Some(TaskOutcome::Failed));
    let (state, _) = applied(processing().next(&fail(TaskRetryClass::Never, 3), at(5)));
    assert_eq!(
        state.phase,
        TaskPhase::Failed {
            finished_at: at(5),
            retry: TaskFailureRetry::Never
        }
    );

    let (state, effects) =
        applied(processing().next(&TaskEvent::Release { token: token(3) }, at(5)));
    assert_eq!(state.phase, TaskPhase::Retry { due: at(5) });
    assert_eq!(state.attempts, 1, "a release does not count");
    assert_eq!(effects.lease, TaskLeaseEffect::Ended);
    assert_eq!(
        refused(canceling().next(&TaskEvent::Release { token: token(3) }, at(5))),
        TaskRefusal::CancellationRequested
    );
    // A late worker event after a release.
    let released = queued(TaskPhase::Retry { due: at(5) });
    assert_eq!(
        refused(released.next(&TaskEvent::Succeed { token: token(3) }, at(6))),
        TaskRefusal::Stale
    );
}

#[test]
fn cancellation() {
    let acknowledge = TaskEvent::AcknowledgeCancel { token: token(3) };
    let (state, effects) = applied(canceling().next(&acknowledge, at(5)));
    assert_eq!(state.phase, TaskPhase::Canceled { finished_at: at(5) });
    assert_eq!(effects.outcome, Some(TaskOutcome::Canceled));
    assert_eq!(
        refused(processing().next(&acknowledge, at(5))),
        TaskRefusal::NotRequested
    );

    let (state, effects) = applied(processing().next(&TaskEvent::RequestCancel, at(5)));
    assert_eq!(
        state.phase,
        TaskPhase::Canceling {
            lease_expires_at: at(60)
        }
    );
    assert_eq!(effects.outcome, None);
    // A queued task is not finished here: a consumer claims it at once and finishes it.
    let (state, effects) =
        applied(queued(TaskPhase::Pending { due: at(9) }).next(&TaskEvent::RequestCancel, at(5)));
    assert_eq!(
        state.phase,
        TaskPhase::Canceling {
            lease_expires_at: at(5)
        }
    );
    assert_eq!(effects.outcome, None);
    assert_eq!(effects.notify, TaskNotify::Consumers);
    let (claimed, _) = applied(state.next(&TaskEvent::Claim { lease_ttl: LEASE }, at(5)));
    assert_eq!(
        claimed.phase,
        TaskPhase::Canceling {
            lease_expires_at: at(65)
        },
        "claimable at the request's own time, to be finished"
    );
    assert_eq!(
        refused(canceling().next(&TaskEvent::RequestCancel, at(5))),
        TaskRefusal::AlreadyRequested
    );
    assert_eq!(
        refused(
            queued(TaskPhase::Succeeded { finished_at: at(0) })
                .next(&TaskEvent::RequestCancel, at(5))
        ),
        TaskRefusal::Finished
    );
}

#[test]
fn failed_finishes() {
    let finish_failed = |token, budget| TaskEvent::FinishFailed {
        token,
        max_attempts: max(budget),
        retry_delay: Duration::from_secs(30),
    };
    let (state, effects) = applied(processing().next(&finish_failed(token(3), 3), at(5)));
    assert_eq!(state.phase, TaskPhase::Retry { due: at(35) });
    assert_eq!(state.attempts, 2);
    assert_eq!(effects.lease, TaskLeaseEffect::Ended);
    assert_eq!(effects.notify, TaskNotify::Consumers);
    assert_eq!(effects.quarantine, TaskQuarantine::No);
    assert_eq!(effects.outcome, None);

    let (state, effects) = applied(canceling().next(&finish_failed(token(3), 3), at(5)));
    assert_eq!(
        state.phase,
        TaskPhase::Canceling {
            lease_expires_at: at(35)
        },
        "a requested cancellation stays requested, for the next claim to finish"
    );
    assert_eq!(effects.quarantine, TaskQuarantine::No);

    // The budget: below it the task waits for its next claim; reaching it sets the task aside.
    let spent = |attempts| TaskState {
        attempts,
        ..processing()
    };
    let (state, effects) = applied(spent(1).next(&finish_failed(token(3), 3), at(5)));
    assert_eq!(state.attempts, 2);
    assert_eq!(effects.quarantine, TaskQuarantine::No);
    let (state, effects) = applied(spent(2).next(&finish_failed(token(3), 3), at(5)));
    assert_eq!(state.attempts, 3);
    assert_eq!(effects.quarantine, TaskQuarantine::SetAside);
    assert_eq!(effects.notify, TaskNotify::Nobody, "nothing to claim");

    assert_eq!(
        refused(processing().next(&finish_failed(token(0), 3), at(5))),
        TaskRefusal::Stale
    );
    assert_eq!(
        refused(
            queued(TaskPhase::Succeeded { finished_at: at(0) })
                .next(&finish_failed(token(3), 3), at(5))
        ),
        TaskRefusal::Finished
    );
}

#[test]
fn readmission() {
    let set_aside = |phase| TaskState {
        phase,
        attempts: 3,
        set_aside: TaskSetAside::ForFinish,
        ..processing()
    };
    let (state, effects) =
        applied(set_aside(TaskPhase::Retry { due: at(99) }).next(&TaskEvent::ManualRetry, at(5)));
    assert_eq!(state.phase, TaskPhase::Retry { due: at(5) });
    assert_eq!((state.attempts, state.set_aside), (0, TaskSetAside::No));
    assert_eq!(effects.quarantine, TaskQuarantine::Lift);
    assert_eq!(effects.notify, TaskNotify::Consumers);
    let (state, _) = applied(
        set_aside(TaskPhase::Canceling {
            lease_expires_at: at(99),
        })
        .next(&TaskEvent::ManualRetry, at(5)),
    );
    assert_eq!(
        state.phase,
        TaskPhase::Canceling {
            lease_expires_at: at(5)
        }
    );
    // Not set aside: an operator's retry of a queued or canceling task changes nothing.
    for phase in [
        TaskPhase::Retry { due: at(99) },
        TaskPhase::Canceling {
            lease_expires_at: at(99),
        },
    ] {
        assert_eq!(
            refused(queued(phase).next(&TaskEvent::ManualRetry, at(5))),
            TaskRefusal::NotFailed
        );
    }
}

#[test]
fn manual_retry_and_purge() {
    let failed = |retry| {
        queued(TaskPhase::Failed {
            finished_at: at(0),
            retry,
        })
    };
    let (state, effects) =
        applied(failed(TaskFailureRetry::Manual).next(&TaskEvent::ManualRetry, at(5)));
    assert_eq!(state.phase, TaskPhase::Pending { due: at(5) });
    assert_eq!(state.attempts, 0);
    assert_eq!(effects.notify, TaskNotify::Consumers);
    assert_eq!(
        refused(failed(TaskFailureRetry::Never).next(&TaskEvent::ManualRetry, at(5))),
        TaskRefusal::NotRetryable
    );
    assert_eq!(
        refused(processing().next(&TaskEvent::ManualRetry, at(5))),
        TaskRefusal::NotFailed
    );

    let purge = |before| TaskEvent::Purge {
        finished_before: before,
    };
    assert_eq!(
        failed(TaskFailureRetry::Never).next(&purge(at(1)), at(5)),
        TaskTransition::Purged
    );
    assert_eq!(
        refused(failed(TaskFailureRetry::Never).next(&purge(at(0)), at(5))),
        TaskRefusal::Retained,
        "the boundary is exclusive"
    );
    assert_eq!(
        refused(processing().next(&purge(LATEST), at(5))),
        TaskRefusal::Retained
    );
}
