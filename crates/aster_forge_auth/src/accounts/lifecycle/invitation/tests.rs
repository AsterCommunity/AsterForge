//! The invitation lifecycle over every state and event: invariants that hold for each pair, and
//! the documentation's table, rendered from [`next`].

#![expect(
    clippy::let_underscore_must_use,
    clippy::string_slice,
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use std::fmt::Write as _;

use super::*;

/// Where the table starts on the page.
const START: &str = "<!-- invitation-table:start -->";
/// Where it ends.
const END: &str = "<!-- invitation-table:end -->";
/// Set to `1`, the page's table is written instead of compared. Its own variable, apart from the
/// account table's (`ASTER_FORGE_UPDATE_LIFECYCLE_TABLE`), so the two tests never write the page
/// at once.
const UPDATE: &str = "ASTER_FORGE_UPDATE_INVITATION_TABLE";

const STATES: [State; 5] = [
    State::Absent,
    State::Pending,
    State::Expired,
    State::Accepted,
    State::Revoked,
];

/// Each issue as far as its answers go: nothing answered, refused by the product, allowed, then
/// allowed with each owner of the address.
const EVENTS: [Event; 8] = [
    Event::Issue {
        allowed: None,
        address: None,
    },
    Event::Issue {
        allowed: Some(Permission::Refused),
        address: None,
    },
    Event::Issue {
        allowed: Some(Permission::Allowed),
        address: None,
    },
    Event::Issue {
        allowed: Some(Permission::Allowed),
        address: Some(AddressOwner::Nobody),
    },
    Event::Issue {
        allowed: Some(Permission::Allowed),
        address: Some(AddressOwner::LiveAccount),
    },
    Event::Supersede,
    Event::Revoke,
    Event::Accept,
];

#[test]
fn invariants_hold_for_every_state_and_event() {
    for state in STATES {
        for event in EVENTS {
            let context = format!("{state:?} / {event:?}");
            let transition = match next(state, &mut event.clone()) {
                Decision::Next(transition) => transition,
                Decision::Refused(refusal) => {
                    refusal_invariants(&refusal, &context);
                    continue;
                }
                Decision::Need(need) => {
                    need_invariants(state, event, &need, &context);
                    continue;
                }
            };
            let effects = &transition.effects;
            // Only an issue starts an invitation, and it inserts the row and mails its link once.
            if state == State::Absent || transition.state == State::Pending {
                assert_eq!(state, State::Absent, "{context}");
                assert!(matches!(event, Event::Issue { .. }), "{context}");
                assert_eq!(effects, &[Effect::Insert, Effect::MailLink], "{context}");
            }
            // Nothing leaves an expired, accepted or revoked invitation.
            assert!(
                !matches!(state, State::Expired | State::Accepted | State::Revoked),
                "{context}"
            );
            // Leaving a pending invitation ends its row first, and its link with it: an ended
            // invitation never keeps a live link.
            if state == State::Pending {
                assert_eq!(effects.first(), Some(&Effect::End), "{context}");
                assert!(
                    effects.contains(&Effect::RevokeLink) || effects.contains(&Effect::ConsumeLink),
                    "{context}"
                );
                assert!(!effects.contains(&Effect::MailLink), "{context}");
            }
            // Only an acceptance makes an accepted invitation, and it consumes the link.
            if transition.state == State::Accepted {
                assert_eq!(event, Event::Accept, "{context}");
                assert!(effects.contains(&Effect::ConsumeLink), "{context}");
            }
            // Only an issue the product allowed for an address nobody has makes an invitation.
            if let Event::Issue { allowed, address } = event {
                assert_eq!(allowed, Some(Permission::Allowed), "{context}");
                assert_eq!(address, Some(AddressOwner::Nobody), "{context}");
            }
            // An expired invitation is never revived: no transition reaches `Expired`, which only
            // the clock decides.
            assert_ne!(transition.state, State::Expired, "{context}");
        }
    }
}

/// A refusal writes nothing but its audits, and only the product's refusal audits: one
/// `AdministrationRefused(Invite)`, no notice.
fn refusal_invariants(refusal: &Refusal, context: &str) {
    let expected = match refusal.reason {
        Reason::ProductRefused => vec![Audit::of(AccountEvent::AdministrationRefused(
            AdminAction::Invite,
        ))],
        Reason::EmailTaken | Reason::Exists | Reason::NotPending => Vec::new(),
    };
    assert_eq!(refusal.audits, expected, "{context}");
}

/// Only an issue to no invitation yet needs anything, and it asks the product before anything
/// else, then who has the address, each once.
fn need_invariants(state: State, event: Event, need: &Need<'_>, context: &str) {
    assert_eq!(state, State::Absent, "{context}");
    let Event::Issue { allowed, address } = event else {
        panic!("only an issue needs a fact: {context}");
    };
    match need {
        Need::MayInvite(_) => assert_eq!(allowed, None, "{context}"),
        Need::AddressOwner(_) => {
            assert_eq!(allowed, Some(Permission::Allowed), "{context}");
            assert_eq!(address, None, "{context}");
        }
    }
}

/// The page compares equal; `ASTER_FORGE_UPDATE_INVITATION_TABLE=1` writes it.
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
    if std::env::var(UPDATE).is_ok_and(|value| value == "1") {
        let updated = format!("{}{START}{rendered}{}", &page[..start], &page[end..]);
        std::fs::write(path, updated).expect("written");
        return;
    }
    assert!(
        page.get(start + START.len()..end) == Some(rendered.as_str()),
        "the invitation table in {} is not the code's: regenerate it with {UPDATE}=1",
        path.display()
    );
}

/// The table: one row per state, one column per event.
fn render() -> String {
    let mut out = String::from("\n\n| State |");
    for event in EVENTS {
        let _ = write!(out, " {} |", event_name(event));
    }
    out.push_str("\n| --- |");
    for _ in EVENTS {
        out.push_str(" --- |");
    }
    out.push('\n');
    for state in STATES {
        let _ = write!(out, "| {state:?} |");
        for event in EVENTS {
            let cell = match next(state, &mut event.clone()) {
                Decision::Next(transition) => {
                    let effects: Vec<String> = transition
                        .effects
                        .iter()
                        .map(|effect| format!("{effect:?}"))
                        .collect();
                    format!("→ {:?}; {}", transition.state, effects.join(", "))
                }
                Decision::Refused(refusal) => {
                    let audits: Vec<&str> = refusal
                        .audits
                        .iter()
                        .map(|audit| audit.event.as_str())
                        .collect();
                    if audits.is_empty() {
                        format!("refused: {:?}", refusal.reason)
                    } else {
                        format!("refused: {:?}; audit {}", refusal.reason, audits.join(", "))
                    }
                }
                Decision::Need(Need::MayInvite(_)) => "needs: the product's decision".to_owned(),
                Decision::Need(Need::AddressOwner(_)) => "needs: who has the address".to_owned(),
            };
            let _ = write!(out, " {cell} |");
        }
        out.push('\n');
    }
    out.push('\n');
    out
}

fn event_name(event: Event) -> String {
    match event {
        Event::Issue { allowed: None, .. } => "Issue".to_owned(),
        Event::Issue {
            allowed: Some(Permission::Refused),
            ..
        } => "Issue, refused by the product".to_owned(),
        Event::Issue {
            allowed: Some(Permission::Allowed),
            address: None,
        } => "Issue, allowed".to_owned(),
        Event::Issue {
            allowed: Some(Permission::Allowed),
            address: Some(owner),
        } => format!("Issue, allowed ({owner:?})"),
        other => format!("{other:?}"),
    }
}

#[test]
fn a_stored_invitation_is_judged_at_its_moment() {
    let expires = DateTime::from_timestamp(1_000, 0).expect("time");
    let before = DateTime::from_timestamp(999, 0).expect("time");
    assert_eq!(State::of(None, expires, before), State::Pending);
    // Expired at its end, not after it.
    assert_eq!(State::of(None, expires, expires), State::Expired);
    // An ended invitation stays as it ended, whatever the time.
    assert_eq!(
        State::of(Some(Ended::Accepted), expires, before),
        State::Accepted
    );
    assert_eq!(
        State::of(Some(Ended::Revoked), expires, expires),
        State::Revoked
    );
}
