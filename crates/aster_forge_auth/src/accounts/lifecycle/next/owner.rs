//! The owner's own events: a registration, an email change, a wrong activation password.

use super::super::audit::AccountEvent;
use super::super::effect::{AddressStanding, Allowances, Audit, Decision, Effects, Links};
use super::super::effect::{Notice, Purpose, Reason, Refusal, Transition, Write};
use super::super::event::{AddressCheck, Ask, Event, LinkBinding, MailedLink, Need, Permission};
use super::super::state::{AccessReview, EmailChange, Live, Password, Standing, State, Window};
use super::{refused, takes_activation};
use crate::accounts::AccountStatus;
use aster_forge_validation::email::NormalizedEmail;

/// What the owner's `event` (as `super::next` dispatches it) does to an account in `state` (`super::next`).
pub(super) fn next<'e, 'a>(state: State, event: &'e mut Event<'a>) -> Decision<'e, 'a> {
    match (state, event) {
        (
            State::Absent,
            Event::Register {
                password_sign_in: false,
                ..
            },
        ) => refused(Reason::PasswordSignInOff),
        (
            State::Absent,
            Event::Register {
                awaits_activation: true,
                ..
            },
        ) => register(Standing::AwaitingActivation(Window::Open)),
        (State::Absent, Event::Register { .. }) => register(Standing::Assumed),
        (State::Live(_) | State::Deleted(_), Event::Register { .. }) => {
            refused(Reason::AccountExists)
        }
        (
            State::Live(live),
            Event::FailActivation {
                address_matches: true,
            },
        ) if takes_activation(live) => Decision::Next(Transition {
            state: State::Live(live),
            effects: Effects {
                audits: vec![Audit::of(AccountEvent::ActivationFailed)],
                ..Effects::default()
            },
        }),
        // An activation the account would refuse anyway: nothing to record (47, #676 B2 Q1).
        (State::Live(_), Event::FailActivation { .. }) => refused(Reason::LinkNotValid),
        // The owner changes their address in a session: an account that may not sign in has
        // none (and an address change would end a wait for activation, which only the
        // activation link or a reset does: 47, #676 Q4).
        (
            State::Live(live),
            Event::RequestEmailChange { .. }
            | Event::CancelEmailChange
            | Event::ConfirmEmailChange { .. },
        ) if !live.may_sign_in() => refused(Reason::MayNotSignIn),
        // The account's own address, proven already: nothing to ask for.
        (State::Live(live), Event::RequestEmailChange { own: true, .. })
            if live.standing == Standing::Proven =>
        {
            refused(Reason::NothingToDo)
        }
        // A resend of a change whose stored link no longer binds the address the account has
        // (the confirmed address it was asked from moved since, or the link carries no
        // binding): its link confirms nothing and there is nothing to mail again. Nothing is
        // written: the change stays pending for the owner to cancel, or for a new request to
        // replace.
        (
            State::Live(_),
            Event::RequestEmailChange {
                binding: Some(LinkBinding::Moved),
                ..
            },
        ) => refused(Reason::NothingToMail),
        (
            State::Live(live),
            Event::RequestEmailChange {
                address, admitted, ..
            },
        ) => request_email_change(live, address, admitted),
        (State::Live(live), Event::CancelEmailChange) => cancel_email_change(live),
        (
            State::Live(live),
            Event::ConfirmEmailChange {
                link,
                address,
                admitted,
                check,
            },
        ) => confirm_email_change(live, *link, *address, admitted, check),
        // No account, or not the owner's event.
        _ => refused(Reason::NoAccount),
    }
}

/// A registration, from no account only, password sign-in on (refused otherwise):
/// the insert, active with its password set, with `standing` (awaiting its activation mail in a
/// window that runs, or assumed at once). Nothing is audited: a registration answers alike
/// whether its address is free or taken.
fn register<'e, 'a>(standing: Standing) -> Decision<'e, 'a> {
    Decision::Next(Transition {
        state: State::Live(Live {
            status: AccountStatus::Active,
            standing,
            password: Password::Set,
            email_change: EmailChange::None,
            access_review: AccessReview::Done,
        }),
        effects: Effects {
            writes: vec![Write::Create {
                standing,
                must_change_password: false,
                status: AccountStatus::Active,
            }],
            ..Effects::default()
        },
    })
}

/// The owner's request to change their address (not their own address already proven: [`next`]
/// refuses that). Refused, with the refusal audited, unless the product admits the address; then
/// it awaits confirmation: the decision's one effect is the pending address. The allowances, the
/// link, the mail and the request's audit are the request's own (`AccountFlows`), which applies
/// that one write after the account's allowance is taken, so a used-up allowance writes nothing.
fn request_email_change<'e, 'a>(
    live: Live,
    address: &'a NormalizedEmail,
    admitted: &'e mut Option<Permission>,
) -> Decision<'e, 'a> {
    match *admitted {
        None => Decision::Need(Need::AdmitsNewAddress {
            address,
            ask: Ask::new(admitted),
        }),
        Some(Permission::Refused) => refused_email_change(Reason::ProductRefused),
        Some(Permission::Allowed) => Decision::Next(Transition {
            state: State::Live(Live {
                email_change: EmailChange::Pending,
                ..live
            }),
            effects: Effects {
                writes: vec![Write::PendingEmail(Some(address))],
                ..Effects::default()
            },
        }),
    }
}

/// The owner's cancellation of a pending email change: nothing pending is nothing to do; else
/// the pending address goes, its link ends, and the cancellation is audited.
fn cancel_email_change<'e, 'a>(live: Live) -> Decision<'e, 'a> {
    if live.email_change == EmailChange::None {
        return refused(Reason::NothingToDo);
    }
    Decision::Next(Transition {
        state: State::Live(Live {
            email_change: EmailChange::None,
            ..live
        }),
        effects: Effects {
            writes: vec![Write::PendingEmail(None)],
            links: vec![Links::Of(Purpose::EmailChange)],
            audits: vec![Audit::of(AccountEvent::EmailChangeCancelled)],
            ..Effects::default()
        },
    })
}

/// The owner's confirmation of a pending email change by its link. Refused, with the refusal
/// audited and the link kept, unless the pending address is the link's and the product admits
/// it. Then, another live account having the address meanwhile, the change ends: the pending
/// address goes, the link is spent, the refusal audited (the owner chooses another). The
/// account's own address is proven by its mailbox without a change (#865): nothing is pending,
/// the email-change allowance is cleared, the link spent and the proof audited, with no notice.
/// Else the address changes, proven by its mailbox, the email-change allowance is cleared, the
/// link spent, and the former address hears of it with the audit. No session or other link ends:
/// the owner's own change keeps them (47, #676 Q2).
fn confirm_email_change<'e, 'a>(
    live: Live,
    link: MailedLink<'a>,
    address: Option<&'a NormalizedEmail>,
    admitted: &'e mut Option<Permission>,
    check: &'e mut Option<AddressCheck>,
) -> Decision<'e, 'a> {
    let Some(address) = address.filter(|_| live.email_change == EmailChange::Pending) else {
        return refused_email_change(Reason::LinkNotValid);
    };
    match *admitted {
        None => {
            return Decision::Need(Need::AdmitsNewAddress {
                address,
                ask: Ask::new(admitted),
            });
        }
        Some(Permission::Refused) => return refused_email_change(Reason::ProductRefused),
        Some(Permission::Allowed) => {}
    }
    match *check {
        None => Decision::Need(Need::CheckAddress {
            address,
            ask: Ask::new(check),
        }),
        Some(AddressCheck::Taken) => Decision::Next(Transition {
            state: State::Live(Live {
                email_change: EmailChange::None,
                ..live
            }),
            effects: Effects {
                writes: vec![Write::PendingEmail(None)],
                spend_link: Some(link),
                audits: vec![Audit::of(AccountEvent::EmailChangeRefused)],
                ..Effects::default()
            },
        }),
        Some(AddressCheck::Same) => Decision::Next(Transition {
            state: State::Live(Live {
                standing: Standing::Proven,
                email_change: EmailChange::None,
                ..live
            }),
            effects: Effects {
                writes: vec![Write::PendingEmail(None), Write::Prove],
                allowances: Allowances::Clear(Purpose::EmailChange),
                spend_link: Some(link),
                audits: vec![Audit::of(AccountEvent::ProvenByEmailChange)],
                ..Effects::default()
            },
        }),
        Some(AddressCheck::Free) => Decision::Next(Transition {
            state: State::Live(Live {
                standing: Standing::Proven,
                email_change: EmailChange::None,
                ..live
            }),
            effects: Effects {
                writes: vec![Write::Email {
                    address,
                    standing: AddressStanding::Proven,
                }],
                allowances: Allowances::Clear(Purpose::EmailChange),
                spend_link: Some(link),
                audits: vec![Audit {
                    event: AccountEvent::EmailChanged,
                    notice: Some(Notice::EmailChanged),
                }],
                ..Effects::default()
            },
        }),
    }
}

/// A refused email-change confirmation: audited, nothing else written.
fn refused_email_change<'e, 'a>(reason: Reason) -> Decision<'e, 'a> {
    Decision::Refused(Refusal {
        reason,
        audits: vec![Audit::of(AccountEvent::EmailChangeRefused)],
    })
}
