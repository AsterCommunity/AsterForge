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

fn outcomes() -> [ScheduledRunOutcome; 4] {
    [
        ScheduledRunOutcome::Degraded {
            code: "partial",
            text: "the cache answers slowly".to_owned(),
        },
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
            for severity in [ScheduledSeverity::Degraded, ScheduledSeverity::Failed] {
                states.push(ScheduledRunState {
                    health: ScheduledHealth::Failing {
                        since: at(-10),
                        consecutive: NonZeroU32::new(consecutive).expect("nonzero"),
                        severity,
                    },
                    last_worked_at,
                });
            }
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

/// The events a transition writes, in order.
fn written(transition: &ScheduledRunTransition) -> Vec<&ScheduledRunEvent> {
    transition.events.iter().flatten().collect()
}

/// How many runs the transition's `recovered` event carries (0 without one).
fn recovered(events: &[&ScheduledRunEvent]) -> u32 {
    events
        .iter()
        .map(|event| match event {
            ScheduledRunEvent::Recovered { failures } => failures.get(),
            ScheduledRunEvent::Worked { .. }
            | ScheduledRunEvent::Degraded { .. }
            | ScheduledRunEvent::Failed { .. } => 0,
        })
        .sum()
}

/// Invariants 1, 4, 5, 6 and the events' counts for one transition.
fn check(from: &ScheduledRunState, outcome: &ScheduledRunOutcome, now: DateTime<Utc>) {
    let context = format!("{from:?} + {outcome:?}");
    let transition = from.next(outcome, now);
    let events = written(&transition);
    let state = transition.state;
    // An event never follows an empty slot: the array is filled in order.
    assert!(
        transition.events[0].is_some() || transition.events[1].is_none(),
        "{context}"
    );
    match outcome {
        ScheduledRunOutcome::Idle => {
            // 1. Idle writes an event only as a recovery.
            assert!(
                events
                    .iter()
                    .all(|event| matches!(event, ScheduledRunEvent::Recovered { .. })),
                "{context}"
            );
            assert_eq!(failures(&state), 0, "{context}");
        }
        ScheduledRunOutcome::Worked { summary } => {
            // 5. Every Worked writes exactly one worked event, the last, with its summary.
            assert_eq!(
                events.last(),
                Some(&&ScheduledRunEvent::Worked {
                    summary: summary.clone()
                }),
                "{context}"
            );
            assert_eq!(
                events
                    .iter()
                    .filter(|event| matches!(event, ScheduledRunEvent::Worked { .. }))
                    .count(),
                1,
                "{context}"
            );
            assert_eq!(state.last_worked_at, Some(now), "{context}");
            assert_eq!(failures(&state), 0, "{context}");
        }
        ScheduledRunOutcome::Degraded { code, text }
        | ScheduledRunOutcome::Failed { code, text } => {
            let severity = if matches!(outcome, ScheduledRunOutcome::Degraded { .. }) {
                ScheduledSeverity::Degraded
            } else {
                ScheduledSeverity::Failed
            };
            // 4. Each Degraded or Failed adds exactly one failure (saturating at the type's end),
            // and the task's severity is the run's.
            assert_eq!(
                failures(&state),
                failures(from).saturating_add(1),
                "{context}"
            );
            assert!(
                matches!(state.health, ScheduledHealth::Failing { severity: got, .. } if got == severity),
                "{context}"
            );
            // 2. Only a failure run's first failure writes an event (`degraded` or `failed` by
            // its severity), carrying the run's error.
            let (code, text) = ((*code).to_owned(), text.clone());
            let event = match severity {
                ScheduledSeverity::Degraded => ScheduledRunEvent::Degraded { code, text },
                ScheduledSeverity::Failed => ScheduledRunEvent::Failed { code, text },
            };
            let expected = (failures(from) == 0).then_some(event);
            assert_eq!(
                events.iter().copied().cloned().collect::<Vec<_>>(),
                expected.into_iter().collect::<Vec<_>>(),
                "{context}"
            );
        }
    }
    // 6. last_worked_at changes only on Worked.
    if !matches!(outcome, ScheduledRunOutcome::Worked { .. }) {
        assert_eq!(state.last_worked_at, from.last_worked_at, "{context}");
    }
    // 3. A run that ends a failure run of n failures writes one recovery carrying n.
    // A run that leaves the task failing writes no recovery.
    let ended = if failures(&state) == 0 {
        failures(from)
    } else {
        0
    };
    assert_eq!(recovered(&events), ended, "{context}");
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

/// Along every sequence: one `degraded` or `failed` per failure run, at its first failure; one `recovered` per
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
            ScheduledRunOutcome::Degraded { .. } | ScheduledRunOutcome::Failed { .. } => {
                run.saturating_add(1)
            }
            ScheduledRunOutcome::Idle | ScheduledRunOutcome::Worked { .. } => 0,
        };
        for event in written(&next) {
            match event {
                ScheduledRunEvent::Degraded { .. } | ScheduledRunEvent::Failed { .. } => {
                    assert_eq!(run, 0);
                }
                ScheduledRunEvent::Recovered { failures } => assert_eq!(failures.get(), run),
                ScheduledRunEvent::Worked { .. } => {}
            }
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
    assert!(visited > 80_000, "{visited} runs");
}
