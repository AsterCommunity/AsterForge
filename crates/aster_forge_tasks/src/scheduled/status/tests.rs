//! The run status invariants (#695 §10), for every state × outcome and along every sequence of
//! outcomes up to [`DEPTH`].

use std::num::NonZeroU32;

use chrono::{DateTime, TimeDelta, TimeZone, Utc};

use super::*;

const DEPTH: usize = 8;

fn at(secs: i64) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
        .single()
        .and_then(|start| start.checked_add_signed(TimeDelta::seconds(secs)))
        .expect("a valid time")
}

fn outcomes() -> [ScheduledRunOutcome; 3] {
    [
        ScheduledRunOutcome::Idle,
        ScheduledRunOutcome::Worked {
            summary: "removed 3".to_owned(),
        },
        ScheduledRunOutcome::Failed {
            code: "store",
            text: "the store did not answer".to_owned(),
        },
    ]
}

fn states() -> Vec<ScheduledRunState> {
    let mut states = Vec::new();
    for last_worked_at in [None, Some(at(-50))] {
        states.push(ScheduledRunState {
            health: ScheduledHealth::Healthy,
            last_worked_at,
        });
        for consecutive in [1, 2, u32::MAX] {
            states.push(ScheduledRunState {
                health: ScheduledHealth::Failing {
                    since: at(-10),
                    consecutive: NonZeroU32::new(consecutive).expect("nonzero"),
                },
                last_worked_at,
            });
        }
    }
    states
}

const fn failures(state: &ScheduledRunState) -> u32 {
    match state.health {
        ScheduledHealth::Healthy => 0,
        ScheduledHealth::Failing { consecutive, .. } => consecutive.get(),
    }
}

/// Invariants 1, 4, 5, 6 and the edges' counts for one transition.
fn check(from: &ScheduledRunState, outcome: &ScheduledRunOutcome, now: DateTime<Utc>) {
    let context = format!("{from:?} + {outcome:?}");
    let ScheduledRunTransition { state, edges } = from.next(outcome, now);
    match outcome {
        ScheduledRunOutcome::Idle => {
            // 1. Idle writes an event only as a recovery edge.
            assert!(
                matches!(
                    edges,
                    ScheduledRunEdges::None | ScheduledRunEdges::Recovered { .. }
                ),
                "{context}"
            );
            assert_eq!(failures(&state), 0, "{context}");
        }
        ScheduledRunOutcome::Worked { .. } => {
            // 5. Every Worked writes exactly one worked event.
            assert!(
                matches!(
                    edges,
                    ScheduledRunEdges::Worked | ScheduledRunEdges::RecoveredThenWorked { .. }
                ),
                "{context}"
            );
            assert_eq!(state.last_worked_at, Some(now), "{context}");
            assert_eq!(failures(&state), 0, "{context}");
        }
        ScheduledRunOutcome::Failed { .. } => {
            // 4. Each Failed adds exactly one failure (saturating at the type's end).
            assert_eq!(
                failures(&state),
                failures(from).saturating_add(1),
                "{context}"
            );
            // 2. Only a failure run's first failure writes `failed`.
            assert_eq!(
                edges == ScheduledRunEdges::Failed,
                failures(from) == 0,
                "{context}"
            );
        }
    }
    // 6. last_worked_at changes only on Worked.
    if !matches!(outcome, ScheduledRunOutcome::Worked { .. }) {
        assert_eq!(state.last_worked_at, from.last_worked_at, "{context}");
    }
    // 3. A run that ends a failure run of n failures writes one recovery carrying n.
    if failures(from) > 0 && failures(&state) == 0 {
        let carried = match edges {
            ScheduledRunEdges::Recovered { failures }
            | ScheduledRunEdges::RecoveredThenWorked { failures } => failures.get(),
            ScheduledRunEdges::None | ScheduledRunEdges::Worked | ScheduledRunEdges::Failed => 0,
        };
        assert_eq!(carried, failures(from), "{context}");
    }
    // 4. Healthy iff no failures.
    assert_eq!(
        matches!(state.health, ScheduledHealth::Healthy),
        failures(&state) == 0,
        "{context}"
    );
}

#[test]
fn every_state_and_outcome_keeps_the_invariants() {
    for state in states() {
        for outcome in outcomes() {
            check(&state, &outcome, at(0));
        }
    }
}

/// Along every sequence: one `failed` per failure run, at its first failure; one `recovered` per
/// failure run that ends, carrying its length; one `worked` per Worked run.
fn explore(state: ScheduledRunState, depth: usize, run: u32, now: i64, visited: &mut usize) {
    let Some(depth) = depth.checked_sub(1) else {
        return;
    };
    for outcome in outcomes() {
        *visited = visited.saturating_add(1);
        let finished = at(now);
        check(&state, &outcome, finished);
        let next = state.next(&outcome, finished);
        let run_length = match outcome {
            ScheduledRunOutcome::Failed { .. } => run.saturating_add(1),
            ScheduledRunOutcome::Idle | ScheduledRunOutcome::Worked { .. } => 0,
        };
        match next.edges {
            ScheduledRunEdges::Failed => assert_eq!(run, 0),
            ScheduledRunEdges::Recovered { failures }
            | ScheduledRunEdges::RecoveredThenWorked { failures } => {
                assert_eq!(failures.get(), run);
            }
            ScheduledRunEdges::None | ScheduledRunEdges::Worked => {}
        }
        if let ScheduledHealth::Failing { since, .. } = next.state.health {
            // The failure run's start stands while it lasts.
            if run > 0 {
                assert_eq!(
                    Some(since),
                    match state.health {
                        ScheduledHealth::Failing { since, .. } => Some(since),
                        ScheduledHealth::Healthy => None,
                    }
                );
            } else {
                assert_eq!(since, finished);
            }
        }
        explore(
            next.state,
            depth,
            run_length,
            now.saturating_add(60),
            visited,
        );
    }
}

#[test]
fn every_sequence_keeps_the_invariants() {
    let mut visited = 0;
    // A task that never ran.
    let new = ScheduledRunState {
        health: ScheduledHealth::Healthy,
        last_worked_at: None,
    };
    explore(new, DEPTH, 0, 0, &mut visited);
    assert!(visited > 9_000, "{visited} runs");
}
