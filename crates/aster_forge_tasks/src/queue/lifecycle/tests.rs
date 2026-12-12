//! The lifecycle's invariants, checked for every phase × event pair and along every event
//! sequence up to [`SEQUENCE_DEPTH`] from a queued task, plus the transition table row by row.

#![expect(
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test, and each scenario reads top to bottom"
)]

use std::num::NonZeroU32;
use std::time::Duration;

use chrono::{DateTime, TimeDelta, TimeZone, Utc};

use super::*;
use crate::{LeaseTtl, TaskRetryClass, TaskStatus};

mod table;

const LEASE: LeaseTtl = LeaseTtl::secs::<60>();
const SEQUENCE_DEPTH: usize = 8;

fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
        .single()
        .expect("a valid time")
}

fn at(secs: i64) -> DateTime<Utc> {
    later(t0(), secs)
}

fn later(time: DateTime<Utc>, secs: i64) -> DateTime<Utc> {
    time.checked_add_signed(TimeDelta::seconds(secs))
        .expect("a representable time")
}

const fn token(value: i64) -> ProcessingToken {
    ProcessingToken::new(value)
}

fn max(attempts: u32) -> NonZeroU32 {
    NonZeroU32::new(attempts).expect("a positive budget")
}

/// Every phase, with times before and after `now` = `at(0)`, and each with tokens 5 and the
/// exhausted `i64::MAX`, and 0 or 2 attempts.
fn states() -> Vec<TaskState> {
    let mut phases = Vec::new();
    for time in [at(-100), at(100)] {
        phases.push(TaskPhase::Pending { due: time });
        phases.push(TaskPhase::Retry { due: time });
        phases.push(TaskPhase::Processing {
            lease_expires_at: time,
        });
        phases.push(TaskPhase::Canceling {
            lease_expires_at: time,
        });
        phases.push(TaskPhase::Succeeded { finished_at: time });
        phases.push(TaskPhase::Canceled { finished_at: time });
        for retry in [TaskFailureRetry::Manual, TaskFailureRetry::Never] {
            phases.push(TaskPhase::Failed {
                finished_at: time,
                retry,
            });
        }
    }
    let mut states = Vec::new();
    for phase in phases {
        for token in [token(5), token(i64::MAX)] {
            for attempts in [0, 2] {
                for set_aside in [TaskSetAside::No, TaskSetAside::ForFinish] {
                    states.push(TaskState {
                        phase,
                        token,
                        attempts,
                        set_aside,
                    });
                }
            }
        }
    }
    states
}

/// Every event, each worker event with the state's token and with another one.
fn events(state: &TaskState) -> Vec<TaskEvent> {
    let mut events = vec![
        TaskEvent::Claim { lease_ttl: LEASE },
        TaskEvent::RequestCancel,
        TaskEvent::ManualRetry,
        TaskEvent::Purge {
            finished_before: at(0),
        },
    ];
    let other = ProcessingToken::new(state.token.get().wrapping_sub(1));
    for token in [state.token, other] {
        events.push(TaskEvent::Heartbeat {
            token,
            lease_ttl: LEASE,
        });
        events.push(TaskEvent::Progress {
            token,
            lease_ttl: LEASE,
        });
        events.push(TaskEvent::Succeed { token });
        events.push(TaskEvent::Release { token });
        events.push(TaskEvent::AcknowledgeCancel { token });
        for budget in [1, 3, 4] {
            events.push(TaskEvent::FinishFailed {
                token,
                max_attempts: max(budget),
                retry_delay: Duration::from_secs(30),
            });
        }
        for class in [
            TaskRetryClass::Auto,
            TaskRetryClass::Manual,
            TaskRetryClass::Never,
        ] {
            for budget in [1, 3, 4] {
                events.push(TaskEvent::Fail {
                    token,
                    class,
                    max_attempts: max(budget),
                    retry_delay: Duration::from_secs(30),
                });
            }
        }
    }
    events
}

const fn worker_token(event: &TaskEvent) -> Option<ProcessingToken> {
    match *event {
        TaskEvent::Heartbeat { token, .. }
        | TaskEvent::Progress { token, .. }
        | TaskEvent::Succeed { token }
        | TaskEvent::Fail { token, .. }
        | TaskEvent::Release { token }
        | TaskEvent::AcknowledgeCancel { token }
        | TaskEvent::FinishFailed { token, .. } => Some(token),
        TaskEvent::Claim { .. }
        | TaskEvent::RequestCancel
        | TaskEvent::ManualRetry
        | TaskEvent::Purge { .. } => None,
    }
}

const fn is_terminal(phase: TaskPhase) -> bool {
    matches!(
        phase,
        TaskPhase::Succeeded { .. } | TaskPhase::Failed { .. } | TaskPhase::Canceled { .. }
    )
}

const fn is_queued(phase: TaskPhase) -> bool {
    matches!(phase, TaskPhase::Pending { .. } | TaskPhase::Retry { .. })
}

const fn is_held(phase: TaskPhase) -> bool {
    matches!(
        phase,
        TaskPhase::Processing { .. } | TaskPhase::Canceling { .. }
    )
}

/// Every invariant of one transition; `context` names the pair in a failure.
fn check(from: &TaskState, event: &TaskEvent, now: DateTime<Utc>, context: &str) {
    let transition = from.next(event, now);

    // 1. A worker event whose token is not the task's changes nothing.
    if worker_token(event).is_some_and(|token| token != from.token) {
        assert_eq!(
            transition,
            TaskTransition::Refused(TaskRefusal::Stale),
            "{context}"
        );
    }

    let (to, effects) = match transition {
        TaskTransition::Applied { state, effects } => (state, effects),
        TaskTransition::Purged => {
            // Retention deletes only a finished task, finished before its boundary.
            let TaskEvent::Purge { finished_before } = *event else {
                panic!("{context}: only a purge deletes");
            };
            assert!(
                from.phase
                    .finished_at()
                    .is_some_and(|at| at < finished_before),
                "{context}"
            );
            return;
        }
        TaskTransition::Refused(_) => return,
    };

    // 2. A finished task accepts only an operator's retry of a manual failure.
    if is_terminal(from.phase) {
        assert!(
            matches!(
                (from.phase, event),
                (
                    TaskPhase::Failed {
                        retry: TaskFailureRetry::Manual,
                        ..
                    },
                    TaskEvent::ManualRetry
                )
            ),
            "{context}: a finished task changed"
        );
    }

    // 3. A requested cancellation is never lost: from `Canceling`, only its acknowledgement
    //    (to `Canceled`), a reclaim and a failed finish (staying `Canceling`) apply.
    if matches!(from.phase, TaskPhase::Canceling { .. }) {
        match event {
            TaskEvent::AcknowledgeCancel { .. } => {
                assert!(matches!(to.phase, TaskPhase::Canceled { .. }), "{context}");
            }
            TaskEvent::Claim { .. }
            | TaskEvent::FinishFailed { .. }
            | TaskEvent::Heartbeat { .. }
            | TaskEvent::ManualRetry => {
                assert!(matches!(to.phase, TaskPhase::Canceling { .. }), "{context}");
            }
            _ => panic!("{context}: a pending cancellation was overwritten"),
        }
    }

    // 4. A lease time exists exactly while the task is `Processing` or `Canceling`.
    assert_eq!(
        to.phase.lease_expires_at().is_some(),
        matches!(
            to.phase.status(),
            TaskStatus::Processing | TaskStatus::Canceling
        ),
        "{context}"
    );

    // 5. Only a claim changes the token, by exactly one, and only a claim makes a task held;
    //    a cancellation of a queued task makes it `Canceling` with a lease that already ended,
    //    for the next claim to finish.
    if matches!(event, TaskEvent::Claim { .. }) {
        assert_eq!(Some(to.token), from.token.next(), "{context}");
    } else {
        assert_eq!(to.token, from.token, "{context}");
        if matches!(event, TaskEvent::RequestCancel) && is_queued(from.phase) {
            assert_eq!(
                to.phase,
                TaskPhase::Canceling {
                    lease_expires_at: now
                },
                "{context}"
            );
        } else {
            assert!(
                !is_held(to.phase) || is_held(from.phase),
                "{context}: only a claim makes a task held"
            );
        }
    }

    check_attempts_and_effects(from, &to, effects, event, now, context);
}

/// Invariants 6 to 8 and the effects of an applied transition.
fn check_attempts_and_effects(
    from: &TaskState,
    to: &TaskState,
    effects: TaskEffects,
    event: &TaskEvent,
    now: DateTime<Utc>,
    context: &str,
) {
    // 6. Attempts grow only by a failure or a failed finish, by one, and reset only by an
    //    operator's retry.
    match event {
        TaskEvent::Fail { .. } | TaskEvent::FinishFailed { .. } => {
            assert_eq!(Some(to.attempts), from.attempts.checked_add(1), "{context}");
        }
        TaskEvent::ManualRetry => assert_eq!(to.attempts, 0, "{context}"),
        _ => assert_eq!(to.attempts, from.attempts, "{context}"),
    }

    // 7. A failure is retried automatically only for an automatic class within the budget.
    if let TaskEvent::Fail {
        class,
        max_attempts,
        ..
    } = *event
    {
        let retried = matches!(to.phase, TaskPhase::Retry { .. });
        assert_eq!(
            retried,
            class == TaskRetryClass::Auto && to.attempts < max_attempts.get(),
            "{context}"
        );
        if let TaskPhase::Failed { retry, .. } = to.phase {
            assert_eq!(retry, TaskFailureRetry::of(class), "{context}");
        }
    }

    // 8. An end is reported exactly when the task finishes now, and names how.
    let ended = !is_terminal(from.phase) && is_terminal(to.phase);
    assert_eq!(effects.outcome.is_some(), ended, "{context}");
    if let Some(end) = effects.outcome {
        let expected = match to.phase {
            TaskPhase::Succeeded { .. } => TaskOutcome::Succeeded,
            TaskPhase::Failed { .. } => TaskOutcome::Failed,
            _ => TaskOutcome::Canceled,
        };
        assert_eq!(end, expected, "{context}");
        assert_eq!(to.phase.finished_at(), Some(now), "{context}");
    }

    // 9. Only a failed finish sets a task aside, and exactly once its attempts reach the budget.
    let set_aside = match *event {
        TaskEvent::FinishFailed { max_attempts, .. } => to.attempts >= max_attempts.get(),
        _ => false,
    };
    assert_eq!(
        effects.quarantine == TaskQuarantine::SetAside,
        set_aside,
        "{context}"
    );
    let readmitted =
        matches!(event, TaskEvent::ManualRetry) && from.set_aside == TaskSetAside::ForFinish;
    assert_eq!(
        effects.quarantine == TaskQuarantine::Lift,
        readmitted,
        "{context}: only an operator's retry of a task set aside lifts the mark"
    );
    // 10. The state says whether the task is set aside: set by a failed finish at its budget,
    //     cleared only by a readmission.
    let expected = match effects.quarantine {
        TaskQuarantine::SetAside => TaskSetAside::ForFinish,
        TaskQuarantine::Lift => TaskSetAside::No,
        TaskQuarantine::No => from.set_aside,
    };
    assert_eq!(to.set_aside, expected, "{context}");

    // The lease effect follows the phases; consumers wake exactly for work queued by it (a
    // cancellation of a queued task included: a consumer finishes it), never for a task set
    // aside.
    let lease = match (is_held(from.phase), is_held(to.phase)) {
        _ if matches!(event, TaskEvent::Claim { .. }) => TaskLeaseEffect::Taken,
        _ if matches!(event, TaskEvent::FinishFailed { .. }) => TaskLeaseEffect::Ended,
        (true, true)
            if matches!(
                event,
                TaskEvent::Heartbeat { .. } | TaskEvent::Progress { .. }
            ) =>
        {
            TaskLeaseEffect::Renewed
        }
        (true, false) => TaskLeaseEffect::Ended,
        _ => TaskLeaseEffect::Unchanged,
    };
    assert_eq!(effects.lease, lease, "{context}");
    let woken = !set_aside
        && (is_queued(to.phase) && !is_queued(from.phase)
            || matches!(event, TaskEvent::RequestCancel) && is_queued(from.phase)
            || readmitted);
    assert_eq!(effects.notify == TaskNotify::Consumers, woken, "{context}");
}

#[test]
fn every_phase_and_event_keeps_the_invariants() {
    let now = at(0);
    let mut checked = 0_usize;
    for state in states() {
        for event in events(&state) {
            check(&state, &event, now, &format!("{state:?} + {event:?}"));
            checked = checked.saturating_add(1);
        }
    }
    assert!(checked > 2_000, "{checked} pairs");
}

/// The events a sequence draws from: the worker events with the task's current token.
fn sequence_events(state: &TaskState) -> [TaskEvent; 12] {
    let current = state.token;
    [
        TaskEvent::Claim { lease_ttl: LEASE },
        TaskEvent::Heartbeat {
            token: current,
            lease_ttl: LEASE,
        },
        TaskEvent::Succeed { token: current },
        TaskEvent::Fail {
            token: current,
            class: TaskRetryClass::Auto,
            max_attempts: max(3),
            retry_delay: Duration::from_secs(1),
        },
        TaskEvent::Fail {
            token: current,
            class: TaskRetryClass::Manual,
            max_attempts: max(3),
            retry_delay: Duration::from_secs(1),
        },
        TaskEvent::Release { token: current },
        TaskEvent::AcknowledgeCancel { token: current },
        TaskEvent::FinishFailed {
            token: current,
            max_attempts: max(3),
            retry_delay: Duration::from_secs(1),
        },
        TaskEvent::RequestCancel,
        TaskEvent::ManualRetry,
        TaskEvent::Purge {
            finished_before: LATEST,
        },
        // A worker of an earlier claim.
        TaskEvent::Succeed {
            token: ProcessingToken::new(current.get().wrapping_sub(1)),
        },
    ]
}

const LATEST: DateTime<Utc> = DateTime::<Utc>::MAX_UTC;

/// What a sequence remembers besides the state.
#[derive(Clone, Copy)]
struct Path {
    state: TaskState,
    now: DateTime<Utc>,
    /// A cancellation was requested and the task has not been queued again since.
    cancel_pending: bool,
}

fn explore(path: Path, depth: usize, visited: &mut usize) {
    let Some(depth) = depth.checked_sub(1) else {
        return;
    };
    // Each step happens either within the lease or after it ended.
    for step in [1, 120] {
        let now = later(path.now, step);
        for event in sequence_events(&path.state) {
            *visited = visited.saturating_add(1);
            check(
                &path.state,
                &event,
                now,
                &format!("{:?} + {event:?}", path.state),
            );
            let TaskTransition::Applied { state, .. } = path.state.next(&event, now) else {
                continue;
            };
            let cancel_pending = path.cancel_pending
                || matches!(
                    state.phase,
                    TaskPhase::Canceling { .. } | TaskPhase::Canceled { .. }
                ) && matches!(event, TaskEvent::RequestCancel);
            // A requested cancellation ends only as `Canceled`.
            if cancel_pending && is_terminal(state.phase) {
                assert!(
                    matches!(state.phase, TaskPhase::Canceled { .. }),
                    "{:?} + {event:?}: a requested cancellation ended as {:?}",
                    path.state,
                    state.phase
                );
            }
            explore(
                Path {
                    state,
                    now,
                    cancel_pending: cancel_pending && !is_queued(state.phase),
                },
                depth,
                visited,
            );
        }
    }
}

#[test]
fn every_sequence_from_a_queued_task_keeps_the_invariants() {
    let mut visited = 0;
    explore(
        Path {
            state: TaskState::queued(at(0)),
            now: at(0),
            cancel_pending: false,
        },
        SEQUENCE_DEPTH,
        &mut visited,
    );
    assert!(visited > 100_000, "{visited} transitions");
}

#[test]
fn an_exhausted_token_refuses_the_claim() {
    let state = TaskState {
        phase: TaskPhase::Pending { due: at(0) },
        token: token(i64::MAX),
        attempts: 0,
        set_aside: TaskSetAside::No,
    };
    assert_eq!(
        state.next(&TaskEvent::Claim { lease_ttl: LEASE }, at(0)),
        TaskTransition::Refused(TaskRefusal::TokenExhausted)
    );
}

#[test]
fn a_retry_due_beyond_the_storable_range_is_capped() {
    let state = TaskState {
        phase: TaskPhase::Processing {
            lease_expires_at: at(60),
        },
        token: token(1),
        attempts: 0,
        set_aside: TaskSetAside::No,
    };
    let TaskTransition::Applied { state, .. } = state.next(
        &TaskEvent::Fail {
            token: token(1),
            class: TaskRetryClass::Auto,
            max_attempts: max(5),
            retry_delay: Duration::MAX,
        },
        at(0),
    ) else {
        panic!("applied");
    };
    assert_eq!(
        state.phase,
        TaskPhase::Retry {
            due: aster_forge_utils::time::LATEST_STORABLE
        }
    );
}
