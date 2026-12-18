//! Where each event happens, against its rule written out: both directions of each decision.

use super::*;

/// Where B2's events and the deliveries happen (some answer of what they ask lets them through),
/// in every state, against each one's rule written out here: both directions, so a rule that
/// refuses too much fails as surely as one that lets too much through.
#[tokio::test]
async fn each_owner_event_and_proof_happens_exactly_where_its_rule_says() {
    let inputs = inputs().await;
    let mut checked = 0_usize;
    for state in states() {
        for event in events(&inputs) {
            let Some(expected) = expected_to_happen(state, &event) else {
                continue;
            };
            let mut happens = false;
            decide(state, event.clone(), &mut |_, decision| {
                happens |= matches!(decision, Decision::Next(_));
            });
            assert_eq!(happens, expected, "{state:?} / {event:?}");
            checked += 1;
        }
    }
    assert!(checked > 0);
}

/// Whether B2's `event` (or a delivery) happens in `state`, by its rule; `None` for the other
/// events.
fn expected_to_happen(state: State, event: &Event<'_>) -> Option<bool> {
    let live = match state {
        State::Live(live) => Some(live),
        State::Absent | State::Deleted(_) => None,
    };
    let takes_activation = |live: Live| {
        live.status == AccountStatus::Active
            && matches!(
                live.standing,
                Standing::AwaitingActivation(Window::Open | Window::None)
            )
    };
    Some(match *event {
        Event::Register {
            password_sign_in, ..
        } => state == State::Absent && password_sign_in,
        // In a session: only an account that may sign in has one. A resend whose stored link
        // no longer binds the address the account has has nothing to mail again.
        Event::RequestEmailChange { own, binding, .. } => live.is_some_and(|live| {
            live.may_sign_in()
                && (!own || live.standing != Standing::Proven)
                && binding != Some(LinkBinding::Moved)
        }),
        Event::CancelEmailChange => {
            live.is_some_and(|live| live.may_sign_in() && live.email_change == EmailChange::Pending)
        }
        Event::ConfirmEmailChange { address, .. } => live.is_some_and(|live| {
            live.may_sign_in() && live.email_change == EmailChange::Pending && address.is_some()
        }),
        Event::FailActivation { address_matches } => {
            address_matches && live.is_some_and(takes_activation)
        }
        #[cfg(feature = "external")]
        Event::CreateThroughProvider { .. } => state == State::Absent,
        #[cfg(feature = "external")]
        Event::ProveThroughProvider => live
            .is_some_and(|live| matches!(live.standing, Standing::Unchecked | Standing::Assumed)),
        #[cfg(feature = "mfa")]
        Event::ProveByEmailCode => live.is_some_and(|live| live.standing == Standing::Assumed),
        // A queued mail: nothing past the registration window; a reset to an active account, an
        // activation to one that takes it, an address-taken notice to any.
        Event::Deliver { delivery, .. } => live.is_some_and(|live| {
            live.standing != Standing::AwaitingActivation(Window::Ended)
                && match delivery {
                    Delivery::PasswordReset => live.status == AccountStatus::Active,
                    Delivery::Activation => takes_activation(live),
                    Delivery::AddressTaken => true,
                }
        }),
        _ => return None,
    })
}
