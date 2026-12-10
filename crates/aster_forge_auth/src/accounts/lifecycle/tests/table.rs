//! The documentation's transition table, rendered from [`next`]: each event with its facts
//! answered, the states grouped by what it does to them.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use super::super::*;

const START: &str = "<!-- lifecycle-table:start -->";
const END: &str = "<!-- lifecycle-table:end -->";
const UPDATE: &str = "ASTER_FORGE_UPDATE_LIFECYCLE_TABLE";

/// Compares the table in the crate's documentation page with the one rendered now; with
/// `ASTER_FORGE_UPDATE_LIFECYCLE_TABLE=1`, writes it.
///
/// The page is found from `CARGO_MANIFEST_DIR` in the workspace (`../../docs/...`): this test runs
/// in the repository, not from a packaged crate, which ships no docs.
pub(super) fn check(changes: &[AdminChange<'_>]) {
    let path = std::path::Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/src/content/docs/crates/aster_forge_auth.md"
    ));
    // LF whatever the checkout made of the page (`.gitattributes` asks for LF; a local
    // `core.autocrlf` may not).
    let page = std::fs::read_to_string(path)
        .expect("the documentation page")
        .replace("\r\n", "\n");
    let (Some(start), Some(end)) = (page.find(START), page.find(END)) else {
        panic!("{} has no {START} … {END} section", path.display());
    };
    let rendered = render(changes);
    let current = &page[start + START.len()..end];
    if std::env::var(UPDATE).is_ok_and(|value| value == "1") {
        let updated = format!("{}{START}{rendered}{}", &page[..start], &page[end..]);
        std::fs::write(path, updated).expect("written");
        return;
    }
    assert!(
        current == rendered,
        "the lifecycle table in {} is not the code's: regenerate it with {UPDATE}=1",
        path.display()
    );
}

/// How a table row answers a batch's facts.
type Answer = Box<dyn Fn(&mut AdminBatch<'_>)>;

/// The events of the table, each with its facts answered and its title.
fn events<'a>(changes: &'a [AdminChange<'a>]) -> Vec<(String, Event<'a>)> {
    let mut events = administered(changes);
    events.extend(upkeep());
    events
}

/// Each administrative change alone, the product allowing it, each fact every way.
fn administered<'a>(changes: &'a [AdminChange<'a>]) -> Vec<(String, Event<'a>)> {
    let mut events = Vec::new();
    for (index, change) in changes.iter().enumerate() {
        let single = std::slice::from_ref(&changes[index]);
        let title = format!("Administer: {}", describe(change));
        let facts: Vec<(&str, Answer)> = match change {
            AdminChange::Rename(_) => vec![
                (
                    "the name is free",
                    Box::new(|b| b.set_claim(0, NameClaim::Free)),
                ),
                (
                    "the name is the account's",
                    Box::new(|b| b.set_claim(0, NameClaim::Same)),
                ),
                (
                    "the name is taken",
                    Box::new(|b| b.set_claim(0, NameClaim::Taken)),
                ),
            ],
            AdminChange::Email(_) => vec![
                (
                    "the address is free",
                    Box::new(|b| b.set_address(0, AddressCheck::Free)),
                ),
                (
                    "the address is the account's",
                    Box::new(|b| b.set_address(0, AddressCheck::Same)),
                ),
                (
                    "the address is taken",
                    Box::new(|b| b.set_address(0, AddressCheck::Taken)),
                ),
            ],
            AdminChange::RemoveSecondFactor => vec![
                (
                    "some removed",
                    Box::new(|b| b.set_second_factors_removed(true)),
                ),
                (
                    "none there",
                    Box::new(|b| b.set_second_factors_removed(false)),
                ),
            ],
            _ => vec![("", Box::new(|_| {}))],
        };
        for (fact, set) in facts {
            let mut batch = AdminBatch::new(single);
            batch.set_allowed(0, true);
            set(&mut batch);
            let title = if fact.is_empty() {
                title.clone()
            } else {
                format!("{title} ({fact})")
            };
            events.push((title, Event::Administer(batch)));
        }
    }
    let mut declined = AdminBatch::new(&changes[..1]);
    declined.set_allowed(0, false);
    events.push((
        "Administer: any change the product declines".to_owned(),
        Event::Administer(declined),
    ));
    events
}

/// The deletion, the release of a name, the upkeep's removal and the access review.
fn upkeep<'a>() -> Vec<(String, Event<'a>)> {
    let mut events = Vec::new();
    for (name, title) in [
        (NameAfterDeletion::Reserve, "Delete, the name reserved"),
        (NameAfterDeletion::Release, "Delete, the name released"),
    ] {
        events.push((
            title.to_owned(),
            Event::Delete {
                name,
                allowed: Some(true),
            },
        ));
    }
    events.push((
        "Delete, declined by the product".to_owned(),
        Event::Delete {
            name: NameAfterDeletion::Reserve,
            allowed: Some(false),
        },
    ));
    events.push((
        "ReleaseName".to_owned(),
        Event::ReleaseName {
            allowed: Some(true),
        },
    ));
    events.push((
        "ReleaseName, declined by the product".to_owned(),
        Event::ReleaseName {
            allowed: Some(false),
        },
    ));
    for (named, renamed, remove, title) in [
        (
            false,
            false,
            None,
            "RemoveUnactivated: no live account has the name",
        ),
        (
            true,
            false,
            None,
            "RemoveUnactivated: the account named, its window over, removal asked",
        ),
        (
            true,
            false,
            Some(true),
            "RemoveUnactivated: the product removes it",
        ),
        (
            true,
            false,
            Some(false),
            "RemoveUnactivated: the product keeps it",
        ),
        (
            true,
            true,
            None,
            "RemoveUnactivated: the account was renamed meanwhile",
        ),
    ] {
        events.push((
            title.to_owned(),
            Event::RemoveUnactivated {
                named,
                renamed,
                remove,
            },
        ));
    }
    events.push(("FinishAccessReview".to_owned(), Event::FinishAccessReview));
    events
}

fn describe(change: &AdminChange<'_>) -> String {
    match change {
        AdminChange::RequirePasswordChange => "RequirePasswordChange".to_owned(),
        AdminChange::TemporaryPassword(_, ways) => format!("TemporaryPassword({ways:?})"),
        AdminChange::Status(status) => format!("Status({status:?})"),
        AdminChange::EndSessions => "EndSessions".to_owned(),
        AdminChange::Activate => "Activate".to_owned(),
        AdminChange::RemoveSecondFactor => "RemoveSecondFactor".to_owned(),
        AdminChange::Rename(_) => "Rename".to_owned(),
        AdminChange::Email(_) => "Email".to_owned(),
    }
}

/// The whole table: one section per event.
fn render(changes: &[AdminChange<'_>]) -> String {
    let mut out = String::from("\n");
    for (title, event) in events(changes) {
        let mut groups: BTreeMap<String, Vec<State>> = BTreeMap::new();
        for state in super::states() {
            groups
                .entry(outcome(state, &next(state, &event)))
                .or_default()
                .push(state);
        }
        let _ = writeln!(out, "\n#### {title}\n");
        out.push_str("| State | Outcome |\n| --- | --- |\n");
        let mut rows: Vec<(String, String)> = Vec::new();
        for (outcome, states) in groups {
            for row in rows_of(&states) {
                rows.push((row, outcome.clone()));
            }
        }
        rows.sort();
        for (row, outcome) in rows {
            let _ = writeln!(out, "| {row} | {outcome} |");
        }
    }
    out.push('\n');
    out
}

/// A decision, as one cell.
fn outcome(before: State, decision: &Decision<'_>) -> String {
    match decision {
        Decision::Need(need) => format!("needs {need:?}"),
        Decision::Refused(refusal) => {
            let mut cell = format!("refused: {:?}", refusal.reason);
            for audit in &refusal.audits {
                let _ = write!(cell, "; audit {}", audit.event.as_str());
            }
            cell
        }
        Decision::Next(transition) => {
            let mut parts = vec![changed(before, transition.state)];
            let effects = &transition.effects;
            if !effects.writes.is_empty() {
                let writes: Vec<String> = effects.writes.iter().map(write_name).collect();
                parts.push(format!("write {}", writes.join(", ")));
            }
            if let Some(sessions) = effects.sessions {
                parts.push(format!("sessions {sessions:?}"));
            }
            if effects.second_factors {
                parts.push("second factors removed".to_owned());
            }
            if effects.allowances {
                parts.push("allowances cleared".to_owned());
            }
            if !effects.links.is_empty() {
                parts.push(format!("links {:?}", effects.links));
            }
            if !effects.hooks.is_empty() {
                parts.push(format!("hooks {:?}", effects.hooks));
            }
            for audit in &effects.audits {
                match audit.notice {
                    Some(notice) => parts.push(format!(
                        "audit {} with notice {notice:?}",
                        audit.event.as_str()
                    )),
                    None => parts.push(format!("audit {}", audit.event.as_str())),
                }
            }
            if effects.end != End::Keep {
                parts.push(format!("end {:?}", effects.end));
            }
            parts.retain(|part| !part.is_empty());
            parts.join("; ")
        }
    }
}

fn write_name(write: &Write<'_>) -> String {
    match write {
        Write::TemporaryPassword(_) => "TemporaryPassword".to_owned(),
        Write::Rename(_) => "Rename".to_owned(),
        Write::Email { standing, .. } => format!("Email({standing:?})"),
        other => format!("{other:?}"),
    }
}

/// What changed from `before` to `after`.
fn changed(before: State, after: State) -> String {
    match (before, after) {
        (State::Live(before), State::Live(after)) => {
            let mut parts = Vec::new();
            if before.status != after.status {
                parts.push(format!("→ {:?}", after.status));
            }
            if before.standing != after.standing {
                parts.push(format!("→ {:?}", after.standing));
            }
            if before.password != after.password {
                parts.push(format!("→ password {:?}", after.password));
            }
            if before.pending_email != after.pending_email {
                parts.push(format!("→ pending email {}", after.pending_email));
            }
            if before.review_due != after.review_due {
                parts.push(format!("→ review due {}", after.review_due));
            }
            if parts.is_empty() {
                "state unchanged".to_owned()
            } else {
                parts.join(", ")
            }
        }
        (before, after) if before == after => "state unchanged".to_owned(),
        (_, after) => format!("→ {after:?}"),
    }
}

/// The dimensions of a live state, as rendered values, for grouping.
fn dims(live: Live) -> [String; 5] {
    [
        format!("{:?}", live.status),
        format!("{:?}", live.standing),
        format!("{:?}", live.password),
        format!("pending {}", live.pending_email),
        format!("review {}", live.review_due),
    ]
}

/// Every value of each dimension, in order.
fn universe() -> [Vec<String>; 5] {
    let mut all: [Vec<String>; 5] = Default::default();
    for state in super::states() {
        if let State::Live(live) = state {
            for (index, value) in dims(live).into_iter().enumerate() {
                if !all[index].contains(&value) {
                    all[index].push(value);
                }
            }
        }
    }
    all
}

/// `states` as few rows as it takes: products of value sets, "any" for a whole dimension.
fn rows_of(states: &[State]) -> Vec<String> {
    let mut rows: Vec<String> = states
        .iter()
        .filter(|state| !matches!(state, State::Live(_)))
        .map(|state| format!("{state:?}"))
        .collect();
    let live: Vec<[String; 5]> = states
        .iter()
        .filter_map(|state| match state {
            State::Live(live) => Some(dims(*live)),
            State::Absent | State::Deleted(_) => None,
        })
        .collect();
    if !live.is_empty() {
        factor(&live, &universe(), &mut rows);
    }
    rows
}

fn factor(set: &[[String; 5]], universe: &[Vec<String>; 5], rows: &mut Vec<String>) {
    let projections: Vec<Vec<String>> = (0..5)
        .map(|dim| {
            universe[dim]
                .iter()
                .filter(|value| set.iter().any(|state| &state[dim] == *value))
                .cloned()
                .collect()
        })
        .collect();
    let product: usize = projections.iter().map(Vec::len).product();
    if product == set.len() {
        let cells: Vec<String> = projections
            .iter()
            .enumerate()
            .filter(|(dim, values)| values.len() < universe[*dim].len())
            .map(|(_, values)| values.join(" / "))
            .collect();
        rows.push(if cells.is_empty() {
            "any live".to_owned()
        } else {
            format!("live: {}", cells.join(", "))
        });
        return;
    }
    let dim = (0..5)
        .find(|&dim| projections[dim].len() > 1)
        .expect("a set that is not a product varies somewhere");
    for value in &projections[dim] {
        let part: Vec<[String; 5]> = set
            .iter()
            .filter(|state| &state[dim] == value)
            .cloned()
            .collect();
        factor(&part, universe, rows);
    }
}
