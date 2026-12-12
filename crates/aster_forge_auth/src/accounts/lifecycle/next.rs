//! The transition function: the only place that decides what an event does to an account.

mod admin;

use super::audit::{AccountEvent, AdminAction};
use super::effect::{Allowances, Audit, Decision, Effects, End, FactorRemoval, Hook, Links};
use super::effect::{Notice, Reason, Refusal, Sessions, Transition, Write};
use super::event::{Ask, ExpiredRegistration, Holder, Permission};
use super::event::{Event, NameAfterDeletion, Need, SessionOrigin};
use super::state::{
    AccessReview, DeletedName, EmailChange, Live, Password, Standing, State, Window,
};
use crate::accounts::{AccountStatus, NewAccount};
use crate::credentials::NewPasswordHash;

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
        (State::Live(_) | State::Deleted(_), Event::Create { .. }) => {
            refused(Reason::AccountExists)
        }
        #[cfg(feature = "invitations")]
        (state, Event::AcceptInvitation) => accept_invitation(state),
        (State::Live(live), Event::Administer(batch)) => admin::administer(live, batch),
        (State::Live(live), Event::ChangeOwnPassword { password }) => {
            change_own_password(live, password)
        }
        (State::Live(_), Event::Delete { name, allowed }) => match *allowed {
            None => Decision::Need(Need::MayDelete(Ask::new(allowed))),
            Some(Permission::Refused) => refused_by_product(AdminAction::Delete),
            Some(Permission::Allowed) => Decision::Next(Transition {
                state: State::Deleted(match *name {
                    NameAfterDeletion::Reserve => DeletedName::Reserved,
                    NameAfterDeletion::Release => DeletedName::Released,
                }),
                effects: Effects {
                    sessions: Some(Sessions::Delete),
                    second_factors: FactorRemoval::Remove,
                    allowances: Allowances::Delete,
                    links: vec![Links::All],
                    hooks: vec![Hook::RemoveCredentials, Hook::AccountDeleted],
                    // The audit names the account as it was: who was deleted.
                    audits: vec![Audit::of(AccountEvent::Administered(AdminAction::Delete))],
                    end: End::MarkDeleted {
                        release_name: matches!(*name, NameAfterDeletion::Release),
                    },
                    ..Effects::default()
                },
            }),
        },
        (State::Deleted(name), Event::ReleaseName { allowed }) => match (*allowed, name) {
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
        },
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
            | Event::Delete { .. }
            | Event::FinishAccessReview { .. }
            | Event::SignIn { .. },
        )
        | (State::Absent | State::Live(_), Event::ReleaseName { .. }) => refused(Reason::NoAccount),
    }
}

/// An administrator's creation: an active account whose address is assumed (an administrator
/// can waive the proof of an address, not supply it), with the password it was given, a change
/// of it due when the administrator asks. Nothing is pending and no session exists to end.
fn create<'a>(new: &'a NewAccount<'a>) -> Decision<'static, 'a> {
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
                must_change_password: new.must_change_password,
            }],
            audits: vec![Audit::of(AccountEvent::Administered(AdminAction::Create))],
            ..Effects::default()
        },
    })
}

/// An invitation's acceptance, from no account only: the insert, assumed as every creation
/// inserts, then the address proven (the invitee opened the link only the mail to it carried),
/// audited.
#[cfg(feature = "invitations")]
fn accept_invitation<'a>(state: State) -> Decision<'static, 'a> {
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
                    must_change_password: false,
                },
                Write::Prove,
            ],
            audits: vec![Audit::of(AccountEvent::CreatedThroughInvitation)],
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
fn change_own_password(live: Live, password: &NewPasswordHash) -> Decision<'static, '_> {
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
            links: vec![Links::PasswordReset],
            audits: vec![Audit {
                event: AccountEvent::PasswordChanged,
                notice: Some(Notice::PasswordChanged),
            }],
            ..Effects::default()
        },
    })
}
