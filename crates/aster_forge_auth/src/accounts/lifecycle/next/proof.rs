//! The proofs of an account's address by others than its owner's mailbox link, and the account
//! an external provider creates (features `external`, `mfa`).

use super::super::audit::AccountEvent;
#[cfg(feature = "external")]
use super::super::effect::Hook;
use super::super::effect::{Audit, Decision, Effects, Reason, Transition, Write};
use super::super::event::Event;
#[cfg(feature = "external")]
use super::super::event::PasswordChangeDue;
#[cfg(feature = "external")]
use super::super::state::{AccessReview, EmailChange, Password};
use super::super::state::{Live, Standing, State};
use super::refused;
#[cfg(feature = "external")]
use crate::accounts::AccountStatus;

/// What a proof or a provider's creation (`event`, as `super::next` dispatches it) does to an account in `state`
/// (`super::next`).
pub(super) fn next<'e, 'a>(state: State, event: &'e mut Event<'a>) -> Decision<'e, 'a> {
    match (state, event) {
        #[cfg(feature = "external")]
        (
            State::Absent,
            Event::CreateThroughProvider {
                authoritative: true,
                display_name,
                password_change,
            },
        ) => create_through_provider(Standing::Proven, *display_name, *password_change),
        #[cfg(feature = "external")]
        (
            State::Absent,
            Event::CreateThroughProvider {
                authoritative: false,
                display_name,
                password_change,
            },
        ) => create_through_provider(Standing::Assumed, *display_name, *password_change),
        #[cfg(feature = "external")]
        (State::Live(_) | State::Deleted(_), Event::CreateThroughProvider { .. }) => {
            refused(Reason::AccountExists)
        }
        // A provider authoritative for the address proves an address nobody or the instance's
        // rules vouched for; never one awaiting activation (the proof would end its wait and its
        // window, which only the activation link or a reset does: 47, #676 Q4).
        #[cfg(feature = "external")]
        (State::Live(live), Event::ProveThroughProvider)
            if matches!(live.standing, Standing::Unchecked | Standing::Assumed) =>
        {
            prove(live, AccountEvent::ProvenThroughProvider)
        }
        #[cfg(feature = "external")]
        (State::Live(live), Event::ProveThroughProvider)
            if matches!(live.standing, Standing::AwaitingActivation(_)) =>
        {
            refused(Reason::AwaitsActivation)
        }
        #[cfg(feature = "external")]
        (State::Live(_), Event::ProveThroughProvider) => refused(Reason::NothingToDo),
        #[cfg(feature = "external")]
        (State::Absent | State::Deleted(_), Event::ProveThroughProvider) => {
            refused(Reason::NoAccount)
        }
        // An email code proves only an assumed address: the codes go to no other unproven one.
        #[cfg(feature = "mfa")]
        (State::Live(live), Event::ProveByEmailCode) if live.standing == Standing::Assumed => {
            prove(live, AccountEvent::ProvenByEmailCode)
        }
        #[cfg(feature = "mfa")]
        (State::Live(_), Event::ProveByEmailCode) => refused(Reason::NothingToDo),
        #[cfg(feature = "mfa")]
        (State::Absent | State::Deleted(_), Event::ProveByEmailCode) => refused(Reason::NoAccount),
        // Not a proof's or a provider's event.
        _ => refused(Reason::NoAccount),
    }
}

/// An external provider's creation, from no account only, ending at `standing` (proven when the
/// provider is authoritative for the address, else assumed): the insert without a password,
/// assumed as every creation inserts, then the proof for a proven one; the product's profile
/// row; audited. Password sign-in on or off alike: the provider is how the account signs in.
/// `password_change` makes a first password due (`Password::NoneMustChange`: the account sets
/// it through the own password change, which proves the request with a recent sign-in).
#[cfg(feature = "external")]
fn create_through_provider<'e>(
    standing: Standing,
    display_name: Option<&str>,
    password_change: PasswordChangeDue,
) -> Decision<'e, '_> {
    let mut writes = vec![Write::Create {
        standing: Standing::Assumed,
        must_change_password: password_change == PasswordChangeDue::Required,
        status: AccountStatus::Active,
    }];
    if standing == Standing::Proven {
        writes.push(Write::Prove);
    }
    Decision::Next(Transition {
        state: State::Live(Live {
            status: AccountStatus::Active,
            standing,
            password: Password::None.with_change(password_change),
            email_change: EmailChange::None,
            access_review: AccessReview::Done,
        }),
        effects: Effects {
            writes,
            hooks: vec![Hook::AccountCreated { display_name }],
            audits: vec![Audit::of(AccountEvent::CreatedThroughProvider)],
            ..Effects::default()
        },
    })
}

/// A proof of the account's address by `proved` (a provider's claims, an email code), which
/// [`next`] reaches only for an address it proves: proven now, audited; nothing else.
fn prove<'e, 'a>(live: Live, proved: AccountEvent) -> Decision<'e, 'a> {
    Decision::Next(Transition {
        state: State::Live(Live {
            standing: Standing::Proven,
            ..live
        }),
        effects: Effects {
            writes: vec![Write::Prove],
            audits: vec![Audit::of(proved)],
            ..Effects::default()
        },
    })
}
