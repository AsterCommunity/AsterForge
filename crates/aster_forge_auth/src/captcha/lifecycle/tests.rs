//! The challenge lifecycle over every state and event: invariants that hold for each pair, and
//! the documentation's table, rendered from [`next`].

#![expect(
    clippy::let_underscore_must_use,
    clippy::string_slice,
    reason = "test code: a panic fails the test"
)]

use std::fmt::Write as _;

use super::*;

const START: &str = "<!-- captcha-table:start -->";
const END: &str = "<!-- captcha-table:end -->";
/// Set to `1`, the page's table is written instead of compared.
const UPDATE: &str = "ASTER_FORGE_UPDATE_CAPTCHA_TABLE";

const STATES: [State; 3] = [State::Absent, State::Open, State::Elapsed];
const EVENTS: [Event; 6] = [
    Event::Correct(AttemptBudget::More),
    Event::Correct(AttemptBudget::Last),
    Event::Correct(AttemptBudget::Spent),
    Event::Wrong(AttemptBudget::More),
    Event::Wrong(AttemptBudget::Last),
    Event::Wrong(AttemptBudget::Spent),
];

/// Every pair is decided, a wrong answer never accepts, and an accepted or consumed attempt
/// leaves no record behind.
#[test]
fn invariants_hold_for_every_state_and_event() {
    for state in STATES {
        for event in EVENTS {
            let transition = next(state, event);
            let context = format!("{state:?} / {event:?}");
            match event {
                Event::Correct(budget) => {
                    let accepted = state == State::Open && budget != AttemptBudget::Spent;
                    if accepted {
                        assert_eq!(transition.outcome, Outcome::Accepted, "{context}");
                        assert_eq!(transition.state, State::Absent, "{context}");
                    } else {
                        assert_eq!(transition.outcome, Outcome::Expired, "{context}");
                        let expected_state = if state == State::Open {
                            State::Open
                        } else {
                            State::Absent
                        };
                        assert_eq!(transition.state, expected_state, "{context}");
                    }
                }
                Event::Wrong(_) => {
                    assert_ne!(transition.outcome, Outcome::Accepted, "{context}");
                    if state != State::Open {
                        assert_eq!(transition.outcome, Outcome::Expired, "{context}");
                        assert_eq!(transition.state, State::Absent, "{context}");
                    }
                }
            }
            // A spent budget leaves an open record in place for a racing request that did get
            // a slot; only an absent or elapsed record is (or becomes) Absent.
            if transition.outcome == Outcome::Expired
                && matches!(state, State::Absent | State::Elapsed)
            {
                assert_eq!(transition.state, State::Absent, "{context}");
            }
        }
    }
}

/// A correct answer on the last budget slot is still accepted; a correct answer with the budget
/// already spent answers expired.
#[test]
fn a_correct_answer_uses_a_budget_slot() {
    let last = next(State::Open, Event::Correct(AttemptBudget::Last));
    assert_eq!(
        last,
        Transition {
            state: State::Absent,
            outcome: Outcome::Accepted
        }
    );
    let spent = next(State::Open, Event::Correct(AttemptBudget::Spent));
    assert_eq!(
        spent,
        Transition {
            state: State::Open,
            outcome: Outcome::Expired
        }
    );
}

/// The wrong answer's three budget answers: `More` and `Last` answer invalid, `Spent` answers
/// expired; none of them deletes the record (a racing request with a slot may still consume it,
/// and the record expires by its TTL).
#[test]
fn the_budget_decides_the_outcome_and_leaves_the_record_to_the_take() {
    let more = next(State::Open, Event::Wrong(AttemptBudget::More));
    assert_eq!(
        more,
        Transition {
            state: State::Open,
            outcome: Outcome::Invalid
        }
    );
    let last = next(State::Open, Event::Wrong(AttemptBudget::Last));
    assert_eq!(
        last,
        Transition {
            state: State::Open,
            outcome: Outcome::Invalid
        }
    );
    let spent = next(State::Open, Event::Wrong(AttemptBudget::Spent));
    assert_eq!(
        spent,
        Transition {
            state: State::Open,
            outcome: Outcome::Expired
        }
    );
}

/// Compares the table in the crate's documentation page with the one rendered now; with
/// `ASTER_FORGE_UPDATE_CAPTCHA_TABLE=1`, writes it.
#[test]
fn the_table_in_the_docs_is_the_code_s() {
    let path = std::path::Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/src/content/docs/crates/aster_forge_auth.md"
    ));
    let page = std::fs::read_to_string(path)
        .expect("the documentation page")
        .replace("\r\n", "\n");
    let (Some(start), Some(end)) = (page.find(START), page.find(END)) else {
        panic!("{} has no {START} … {END} section", path.display());
    };
    let rendered = render();
    let current = &page[start + START.len()..end];
    if std::env::var(UPDATE).is_ok_and(|value| value == "1") {
        let updated = format!("{}{START}{rendered}{}", &page[..start], &page[end..]);
        std::fs::write(path, updated).expect("written");
        return;
    }
    assert!(
        current == rendered,
        "the captcha table in {} is not the code's: regenerate it with {UPDATE}=1",
        path.display()
    );
}

fn render() -> String {
    let mut out = String::new();
    let _ = write!(
        out,
        "\n| State | Correct (More) | Correct (Last) | Correct (Spent) | Wrong (More) | Wrong (Last) | Wrong (Spent) |\n| --- | --- | --- | --- | --- | --- | --- |\n"
    );
    for state in STATES {
        let _ = write!(out, "| {state:?} |");
        for event in EVENTS {
            let transition = next(state, event);
            let _ = write!(out, " → {:?}; {:?} |", transition.state, transition.outcome);
        }
        let _ = writeln!(out);
    }
    out.push('\n');
    out
}
