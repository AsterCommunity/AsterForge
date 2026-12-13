//! The transition function: the only place that decides what an event does to an account.

mod admin;

use super::audit::{AccountEvent, AdminAction};
use super::effect::{AddressStanding, Transition, Write};
use super::effect::{Allowances, Audit, Decision, Effects, End, FactorRemoval, Hook, Links};
use super::effect::{Notice, Purge, Purpose, Reason, Refusal, ResetCredentials, Sessions};
use super::event::{AddressCheck, Ask, ExpiredRegistration, Holder, Permission};
use super::event::{Delivery, Event, MailedLink, NameAfterDeletion, Need, SessionOrigin};
use super::state::{
    AccessReview, DeletedName, EmailChange, Live, Password, Standing, State, Window,
};
use crate::accounts::{AccountStatus, NewAccount};
use crate::credentials::NewPasswordHash;
use aster_forge_validation::email::NormalizedEmail;

/// What `event` does to an account in `state`: a transition (the new state and every effect), a
/// refusal (and the audits it writes), or the fact it still needs, with the event's slot for the
/// answer (so `event` is borrowed mutably; nothing else of it changes). Pure: no clock, no
/// database. The flows lock, read the state, ask this, answer what it needs, and hand the
/// transition to the executor, which alone writes.
pub fn next<'e, 'a>(state: State, event: &'e mut Event<'a>) -> Decision<'e, 'a> {
    match (state, event) {
        (State::Absent, Event::Create { new, allowed }) => match *allowed {
            None => Decision::Need(Need::MayCreate(Ask::new(allowed))),
            Some(Permission::Refused) => refused_by_product(AdminAction::Create),
            Some(Permission::Allowed) => create(new),
        },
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
                awaits_activation, ..
            },
        ) => register(if *awaits_activation {
            Standing::AwaitingActivation(Window::Open)
        } else {
            Standing::Assumed
        }),
        (State::Live(_) | State::Deleted(_), Event::Create { .. } | Event::Register { .. }) => {
            refused(Reason::AccountExists)
        }
        #[cfg(feature = "invitations")]
        (state, Event::AcceptInvitation) => accept_invitation(state),
        #[cfg(feature = "external")]
        (
            State::Absent,
            Event::CreateThroughProvider {
                authoritative: true,
                display_name,
            },
        ) => create_through_provider(Standing::Proven, *display_name),
        #[cfg(feature = "external")]
        (
            State::Absent,
            Event::CreateThroughProvider {
                authoritative: false,
                display_name,
            },
        ) => create_through_provider(Standing::Assumed, *display_name),
        #[cfg(feature = "external")]
        (State::Live(_) | State::Deleted(_), Event::CreateThroughProvider { .. }) => {
            refused(Reason::AccountExists)
        }
        // A provider authoritative for the address proves it, whatever vouched for it before.
        #[cfg(feature = "external")]
        (State::Live(live), Event::ProveThroughProvider) if live.standing != Standing::Proven => {
            prove(live, AccountEvent::ProvenThroughProvider)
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
        (State::Live(live), Event::Administer(batch)) => admin::administer(live, batch),
        (State::Live(live), Event::ChangeOwnPassword { password }) => {
            change_own_password(live, password)
        }
        // A link takes the account only when its address is the account's and password sign-in
        // is on (a reset), or the session version is the one the password passed at (an
        // activation); the state decides the rest.
        (
            State::Live(live),
            Event::ConfirmReset {
                link,
                password,
                address_matches: true,
                password_sign_in: true,
                admitted,
            },
        ) => confirm_reset(live, *link, password, admitted),
        (State::Live(_), Event::ConfirmReset { .. }) => refused_reset(Reason::LinkNotValid),
        (
            State::Live(live),
            Event::ConfirmActivation {
                link,
                address_matches: true,
                version_matches: true,
                admitted,
            },
        ) => confirm_activation(live, *link, admitted),
        (State::Live(_), Event::ConfirmActivation { .. }) => {
            refused_activation(Reason::LinkNotValid)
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
        // The account's own address, proven already: nothing to ask for.
        (State::Live(live), Event::RequestEmailChange { own: true, .. })
            if live.standing == Standing::Proven =>
        {
            refused(Reason::NothingToDo)
        }
        (
            State::Live(live),
            Event::RequestEmailChange {
                address, admitted, ..
            },
        ) => request_email_change(live, *address, admitted),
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
        (State::Live(live), Event::Deliver { delivery, admitted }) => {
            deliver(live, *delivery, admitted)
        }
        (State::Live(_), Event::Delete { name, allowed }) => delete(*name, allowed),
        (State::Deleted(name), Event::ReleaseName { allowed }) => release_name(name, allowed),
        (state, Event::RemoveUnactivated { holder, remove }) => {
            remove_unactivated(state, *holder, remove)
        }
        (State::Live(live), Event::FinishAccessReview { session }) => {
            finish_access_review(live, *session)
        }
        (State::Live(live), Event::SignIn { origin }) => {
            if !live.may_sign_in() {
                refused(Reason::MayNotSignIn)
            } else if live.access_review == AccessReview::Due
                && *origin != SessionOrigin::PasswordReset
            {
                // Until the review is finished the reset's session is the account's only one: a
                // passkey or a linked login of someone else's opens none beside it.
                refused(Reason::AccessReviewInProgress)
            } else {
                // Nothing is written here: the second-factor step opens the session.
                Decision::Next(Transition {
                    state: State::Live(live),
                    effects: Effects::default(),
                })
            }
        }
        (
            State::Absent | State::Deleted(_),
            Event::Administer(_)
            | Event::ChangeOwnPassword { .. }
            | Event::ConfirmReset { .. }
            | Event::ConfirmActivation { .. }
            | Event::FailActivation { .. }
            | Event::RequestEmailChange { .. }
            | Event::CancelEmailChange
            | Event::ConfirmEmailChange { .. }
            | Event::Deliver { .. }
            | Event::Delete { .. }
            | Event::FinishAccessReview { .. }
            | Event::SignIn { .. },
        )
        | (State::Absent | State::Live(_), Event::ReleaseName { .. }) => refused(Reason::NoAccount),
    }
}

/// Whether `event` would happen in `state` as far as [`next`] decides without the answers it
/// asks for: the check before the account's lock, read without it (a [`Need`] counts as
/// passing; the locked decision asks it).
#[must_use]
pub fn preview(state: State, event: &Event<'_>) -> bool {
    !matches!(next(state, &mut event.clone()), Decision::Refused(_))
}

/// A queued mail, under the account's lock: refused when the account's state takes no such mail
/// (nothing at all past its registration window: its removal waits for the lock), then the
/// product's admission. A transition writes nothing: the delivery mails.
fn deliver<'a>(
    live: Live,
    delivery: Delivery,
    admitted: &mut Option<Permission>,
) -> Decision<'_, 'a> {
    let window_ended = live.standing == Standing::AwaitingActivation(Window::Ended);
    let eligible = match delivery {
        Delivery::PasswordReset => live.status == AccountStatus::Active,
        Delivery::Activation => {
            live.status == AccountStatus::Active
                && matches!(live.standing, Standing::AwaitingActivation(_))
        }
        Delivery::AddressTaken => true,
    };
    if window_ended || !eligible {
        return refused(Reason::NotEligible);
    }
    match *admitted {
        None => Decision::Need(Need::Admits(Ask::new(admitted))),
        Some(Permission::Refused) => refused(Reason::ProductRefused),
        Some(Permission::Allowed) => Decision::Next(Transition {
            state: State::Live(live),
            effects: Effects::default(),
        }),
    }
}

/// A deleted account's name released, once the product allows it (and once only).
fn release_name<'a>(name: DeletedName, allowed: &mut Option<Permission>) -> Decision<'_, 'a> {
    match (*allowed, name) {
        (None, _) => Decision::Need(Need::MayReleaseName(Ask::new(allowed))),
        (Some(Permission::Refused), _) => refused_by_product(AdminAction::ReleaseName),
        (Some(Permission::Allowed), DeletedName::Released) => refused(Reason::AlreadyReleased),
        (Some(Permission::Allowed), DeletedName::Reserved) => Decision::Next(Transition {
            state: State::Deleted(DeletedName::Released),
            effects: Effects {
                audits: vec![Audit::of(AccountEvent::Administered(
                    AdminAction::ReleaseName,
                ))],
                end: End::ReleaseName,
                ..Effects::default()
            },
        }),
    }
}

/// A deletion, once the product allows it: the account marked deleted, its name reserved or
/// released, every session, second factor, allowance and link gone, the product told, and the
/// account purge queued.
fn delete<'a>(name: NameAfterDeletion, allowed: &mut Option<Permission>) -> Decision<'_, 'a> {
    match *allowed {
        None => Decision::Need(Need::MayDelete(Ask::new(allowed))),
        Some(Permission::Refused) => refused_by_product(AdminAction::Delete),
        Some(Permission::Allowed) => Decision::Next(Transition {
            state: State::Deleted(match name {
                NameAfterDeletion::Reserve => DeletedName::Reserved,
                NameAfterDeletion::Release => DeletedName::Released,
            }),
            effects: Effects {
                sessions: Some(Sessions::Delete),
                second_factors: FactorRemoval::Remove,
                allowances: Allowances::Delete,
                links: vec![Links::All],
                hooks: vec![Hook::RemoveCredentials, Hook::AccountDeleted],
                purge: Purge::Queue,
                // The audit names the account as it was: who was deleted.
                audits: vec![Audit::of(AccountEvent::Administered(AdminAction::Delete))],
                end: End::MarkDeleted(match name {
                    NameAfterDeletion::Reserve => DeletedName::Reserved,
                    NameAfterDeletion::Release => DeletedName::Released,
                }),
                ..Effects::default()
            },
        }),
    }
}

/// An administrator's creation: an active account whose address is assumed (an administrator
/// can waive the proof of an address, not supply it), with the password it was given, a change
/// of it due when the administrator asks. Nothing is pending and no session exists to end.
fn create<'e, 'a>(new: &'a NewAccount<'a>) -> Decision<'e, 'a> {
    Decision::Next(Transition {
        state: State::Live(Live {
            status: AccountStatus::Active,
            standing: Standing::Assumed,
            password: if new.must_change_password {
                Password::Temporary
            } else {
                Password::Set
            },
            email_change: EmailChange::None,
            access_review: AccessReview::Done,
        }),
        effects: Effects {
            writes: vec![Write::Create {
                standing: Standing::Assumed,
                must_change_password: new.must_change_password,
            }],
            audits: vec![Audit::of(AccountEvent::Administered(AdminAction::Create))],
            ..Effects::default()
        },
    })
}

/// A registration, from no account only, password sign-in on ([`next`] refuses it otherwise):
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
            }],
            ..Effects::default()
        },
    })
}

/// An invitation's acceptance, from no account only: the insert, assumed as every creation
/// inserts, then the address proven (the invitee opened the link only the mail to it carried),
/// audited.
#[cfg(feature = "invitations")]
fn accept_invitation<'e, 'a>(state: State) -> Decision<'e, 'a> {
    if state != State::Absent {
        return refused(Reason::AccountExists);
    }
    Decision::Next(Transition {
        state: State::Live(Live {
            status: AccountStatus::Active,
            standing: Standing::Proven,
            password: Password::Set,
            email_change: EmailChange::None,
            access_review: AccessReview::Done,
        }),
        effects: Effects {
            writes: vec![
                Write::Create {
                    standing: Standing::Assumed,
                    must_change_password: false,
                },
                Write::Prove,
            ],
            audits: vec![Audit::of(AccountEvent::CreatedThroughInvitation)],
            ..Effects::default()
        },
    })
}

/// An external provider's creation, from no account only, ending at `standing` (proven when the
/// provider is authoritative for the address, else assumed): the insert without a password,
/// assumed as every creation inserts, then the proof for a proven one; the product's profile
/// row; audited. Password sign-in on or off alike: the provider is how the account signs in.
#[cfg(feature = "external")]
fn create_through_provider<'e, 'a>(
    standing: Standing,
    display_name: Option<&'a str>,
) -> Decision<'e, 'a> {
    let mut writes = vec![Write::Create {
        standing: Standing::Assumed,
        must_change_password: false,
    }];
    if standing == Standing::Proven {
        writes.push(Write::Prove);
    }
    Decision::Next(Transition {
        state: State::Live(Live {
            status: AccountStatus::Active,
            standing,
            password: Password::None,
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
#[cfg(any(feature = "external", feature = "mfa"))]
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

/// The upkeep's removal of an expired hold: the account the hold's name names, judged under the
/// hold's and the account's locks.
fn remove_unactivated<'a>(
    state: State,
    holder: Holder,
    remove: &mut Option<ExpiredRegistration>,
) -> Decision<'_, 'a> {
    let release = |state| {
        Decision::Next(Transition {
            state,
            effects: Effects {
                end: End::ReleaseHold,
                ..Effects::default()
            },
        })
    };
    let live = match state {
        // No live account has the name (an address taken at registration, an account deleted or
        // renamed away): the hold goes.
        State::Absent if holder == Holder::None => return release(State::Absent),
        // Deleted since the read: its row keeps the name; the next run releases the hold.
        State::Absent | State::Deleted(_) => return refused(Reason::Skipped),
        State::Live(live) => live,
    };
    // Renamed meanwhile, this hold is not its name's; and an account found under no holder is
    // none this run locked (the flow locks only the account the read found): the hold stays.
    if holder != Holder::Named {
        return refused(Reason::Skipped);
    }
    match live.standing {
        // Never free a name while its account's window runs.
        Standing::AwaitingActivation(Window::Open) => refused(Reason::Skipped),
        Standing::AwaitingActivation(Window::Ended) => match *remove {
            None => Decision::Need(Need::RemoveUnactivated(Ask::new(remove))),
            Some(ExpiredRegistration::Keep) => refused(Reason::Kept),
            Some(ExpiredRegistration::Remove) => Decision::Next(Transition {
                state: State::Absent,
                effects: Effects {
                    allowances: Allowances::Delete,
                    links: vec![Links::All],
                    end: End::Remove,
                    ..Effects::default()
                },
            }),
        },
        // Activated (or never awaiting, or imported without a window): the account keeps the
        // name.
        Standing::AwaitingActivation(Window::None)
        | Standing::Unchecked
        | Standing::Assumed
        | Standing::Proven => release(state),
    }
}

/// A refusal that writes nothing.
const fn refused<'e, 'a>(reason: Reason) -> Decision<'e, 'a> {
    Decision::Refused(Refusal {
        reason,
        audits: Vec::new(),
    })
}

/// The product declined `action`: audited, nothing else written.
fn refused_by_product<'e, 'a>(action: AdminAction) -> Decision<'e, 'a> {
    Decision::Refused(Refusal {
        reason: Reason::ProductRefused,
        audits: vec![Audit::of(AccountEvent::AdministrationRefused(action))],
    })
}

/// The end of a due access review, in the session the password reset opened: it goes on, every
/// other session ends.
fn finish_access_review<'e, 'a>(live: Live, session: SessionOrigin) -> Decision<'e, 'a> {
    if !live.may_sign_in() {
        // No session of the account is live: none to carry over.
        refused(Reason::MayNotSignIn)
    } else if live.access_review == AccessReview::Done {
        refused(Reason::NothingToDo)
    } else if session != SessionOrigin::PasswordReset {
        // While the review is due no sign-in but the reset's opens a session
        // (`Event::SignIn`), and the reset ended every earlier one: a session opened
        // another way is the sign-in's rule broken, and it finishes nothing.
        refused(Reason::AccessReviewInProgress)
    } else {
        Decision::Next(Transition {
            state: State::Live(Live {
                access_review: AccessReview::Done,
                ..live
            }),
            effects: Effects {
                writes: vec![Write::FinishAccessReview],
                // The review session goes on unrestricted (unless a password change is
                // due); every other session, restricted to the review, ends.
                sessions: Some(Sessions::CarryOver),
                audits: vec![Audit::of(AccountEvent::AccessReviewFinished)],
                ..Effects::default()
            },
        })
    }
}

/// The owner's own password change, in a live session of theirs: the password set (a due change
/// is done); every other session and pending sign-in ends while this one goes on; the reset
/// links end; "your password changed" is mailed with the audit. A due access review stays due
/// (47, #676 Q1): only the reset's session finishes it.
fn change_own_password<'e>(live: Live, password: &NewPasswordHash) -> Decision<'e, '_> {
    if !live.may_sign_in() {
        return refused(Reason::MayNotSignIn);
    }
    Decision::Next(Transition {
        state: State::Live(Live {
            password: Password::Set,
            ..live
        }),
        effects: Effects {
            writes: vec![Write::Password(password.hash())],
            sessions: Some(Sessions::CarryOver),
            links: vec![Links::Of(Purpose::PasswordReset)],
            audits: vec![Audit {
                event: AccountEvent::PasswordChanged,
                notice: Some(Notice::PasswordChanged),
            }],
            ..Effects::default()
        },
    })
}

/// A reset by a mailed link that still takes the account (its address the account's, password
/// sign-in on: [`next`] refuses it otherwise), under the account's lock. Refused, with the
/// refusal audited, unless the account is active and inside any registration window and the
/// product admits it. Then the password is
/// set (no change due), any email change dropped, the address proven (the mail proved it, which
/// ends a registration window) and the access review made due; every session ends; the reset
/// allowance is cleared, the link spent and every other link and code of the account ended (an
/// earlier one must not take the account back); an unproven account loses what gives access
/// without a sign-in; the product's pending changes go; "your password changed" is mailed with
/// the audit.
fn confirm_reset<'e, 'a>(
    live: Live,
    link: MailedLink<'a>,
    password: &'e mut Option<&'a NewPasswordHash>,
    admitted: &'e mut Option<Permission>,
) -> Decision<'e, 'a> {
    let window_ended = live.standing == Standing::AwaitingActivation(Window::Ended);
    if live.status != AccountStatus::Active || window_ended {
        return refused_reset(Reason::LinkNotValid);
    }
    let Some(password) = *password else {
        return Decision::Need(Need::NewPasswordHash(Ask::new(password)));
    };
    match *admitted {
        None => return Decision::Need(Need::Admits(Ask::new(admitted))),
        Some(Permission::Refused) => return refused_reset(Reason::ProductRefused),
        Some(Permission::Allowed) => {}
    }
    let credentials = live.reset_credentials();
    let mut hooks = Vec::new();
    let mut audits = vec![Audit {
        event: AccountEvent::PasswordReset,
        notice: Some(Notice::PasswordChanged),
    }];
    if credentials == ResetCredentials::Removed {
        hooks.push(Hook::RemoveCredentials);
        audits.push(Audit::of(AccountEvent::CredentialsRemoved));
    }
    hooks.push(Hook::AccountRecovered(credentials));
    Decision::Next(Transition {
        state: State::Live(Live {
            standing: Standing::Proven,
            password: Password::Set,
            email_change: EmailChange::None,
            access_review: AccessReview::Due,
            ..live
        }),
        effects: Effects {
            writes: vec![Write::Reset(password.hash())],
            sessions: Some(Sessions::Every),
            allowances: Allowances::Clear(Purpose::PasswordReset),
            spend_link: Some(link),
            links: vec![Links::All],
            hooks,
            audits,
            ..Effects::default()
        },
    })
}

/// A refused reset: audited, nothing else written.
fn refused_reset<'e, 'a>(reason: Reason) -> Decision<'e, 'a> {
    Decision::Refused(Refusal {
        reason,
        audits: vec![Audit::of(AccountEvent::ResetRefused)],
    })
}

/// An activation by a mailed link that still takes the account (its address the account's, the
/// session version the one the password passed at: [`next`] refuses it otherwise) and the
/// password, under the account's lock. Refused, with the refusal audited, unless the account is
/// active and awaits activation with no window or one still running (an ended window refuses it,
/// 47 #676 Q4: the upkeep removes such an account), and the product admits it. Then the address is proven (which ends the
/// wait and its window), the activation allowance cleared, the link spent, and the activation
/// audited.
fn confirm_activation<'e, 'a>(
    live: Live,
    link: MailedLink<'a>,
    admitted: &'e mut Option<Permission>,
) -> Decision<'e, 'a> {
    if !takes_activation(live) {
        return refused_activation(Reason::LinkNotValid);
    }
    match *admitted {
        None => return Decision::Need(Need::Admits(Ask::new(admitted))),
        Some(Permission::Refused) => return refused_activation(Reason::ProductRefused),
        Some(Permission::Allowed) => {}
    }
    Decision::Next(Transition {
        state: State::Live(Live {
            standing: Standing::Proven,
            ..live
        }),
        effects: Effects {
            writes: vec![Write::Prove],
            allowances: Allowances::Clear(Purpose::Activation),
            spend_link: Some(link),
            audits: vec![Audit::of(AccountEvent::Activated)],
            ..Effects::default()
        },
    })
}

/// Whether the account takes an activation by a link to its own address: active, awaiting
/// activation with no window or one still running. The one rule of a confirmation
/// ([`Event::ConfirmActivation`]) and of the record of a wrong password
/// ([`Event::FailActivation`]).
fn takes_activation(live: Live) -> bool {
    live.status == AccountStatus::Active
        && matches!(
            live.standing,
            Standing::AwaitingActivation(Window::Open | Window::None)
        )
}

/// A refused activation: audited, nothing else written.
fn refused_activation<'e, 'a>(reason: Reason) -> Decision<'e, 'a> {
    Decision::Refused(Refusal {
        reason,
        audits: vec![Audit::of(AccountEvent::ActivationRefused)],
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
/// address goes, the link is spent, the refusal audited (the owner chooses another). Else the
/// address changes, proven by its mailbox, the email-change allowance is cleared, the link
/// spent, and the former address hears of it with the audit. No session or other link ends: the
/// owner's own change keeps them (47, #676 Q2).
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
        Some(AddressCheck::Same | AddressCheck::Free) => Decision::Next(Transition {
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
