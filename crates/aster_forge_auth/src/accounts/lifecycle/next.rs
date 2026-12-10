//! The transition function: the only place that decides what an event does to an account.

mod admin;

use super::audit::{AccountEvent, AdminAction};
use super::effect::{Audit, Decision, Effects, End, Hook, Links, Reason, Refusal, Sessions};
use super::effect::{Transition, Write};
use super::event::{Event, NameAfterDeletion, Need};
use super::state::{DeletedName, Live, Standing, State, Window};

/// What `event` does to an account in `state`: a transition (the new state and every effect), a
/// refusal (and the audits it writes), or the fact it still needs. Pure: no clock, no database.
/// The flows lock, read the state, ask this, learn what it needs, and hand the transition to the
/// executor, which alone writes.
pub fn next<'a>(state: State, event: &Event<'a>) -> Decision<'a> {
    match (state, event) {
        (State::Live(live), Event::Administer(batch)) => admin::administer(live, batch),
        (State::Live(_), Event::Delete { name, allowed }) => match allowed {
            None => Decision::Need(Need::MayDelete),
            Some(false) => refused_by_product(AdminAction::Delete),
            Some(true) => Decision::Next(Transition {
                state: State::Deleted(match name {
                    NameAfterDeletion::Reserve => DeletedName::Reserved,
                    NameAfterDeletion::Release => DeletedName::Released,
                }),
                effects: Effects {
                    sessions: Some(Sessions::Delete),
                    second_factors: true,
                    allowances: true,
                    links: vec![Links::All],
                    hooks: vec![Hook::RemoveCredentials, Hook::AccountDeleted],
                    // The audit names the account as it was: who was deleted.
                    audits: vec![Audit::of(AccountEvent::Administered(AdminAction::Delete))],
                    end: End::MarkDeleted {
                        release_name: matches!(name, NameAfterDeletion::Release),
                    },
                    ..Effects::default()
                },
            }),
        },
        (State::Deleted(name), Event::ReleaseName { allowed }) => match (allowed, name) {
            (None, _) => Decision::Need(Need::MayReleaseName),
            (Some(false), _) => refused_by_product(AdminAction::ReleaseName),
            (Some(true), DeletedName::Released) => refused(Reason::AlreadyReleased),
            (Some(true), DeletedName::Reserved) => Decision::Next(Transition {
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
        (
            state,
            Event::RemoveUnactivated {
                named,
                renamed,
                remove,
            },
        ) => remove_unactivated(state, *named, *renamed, *remove),
        (State::Live(live), Event::FinishAccessReview) => {
            if live.review_due {
                Decision::Next(Transition {
                    state: State::Live(Live {
                        review_due: false,
                        ..live
                    }),
                    effects: Effects {
                        writes: vec![Write::FinishAccessReview],
                        ..Effects::default()
                    },
                })
            } else {
                refused(Reason::NothingToDo)
            }
        }
        (
            State::Absent | State::Deleted(_),
            Event::Administer(_) | Event::Delete { .. } | Event::FinishAccessReview,
        )
        | (State::Absent | State::Live(_), Event::ReleaseName { .. }) => refused(Reason::NoAccount),
    }
}

/// The upkeep's removal of an expired hold: the account the hold's name names, judged under the
/// hold's and the account's locks.
fn remove_unactivated<'a>(
    state: State,
    named: bool,
    renamed: bool,
    remove: Option<bool>,
) -> Decision<'a> {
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
        State::Absent if !named => return release(State::Absent),
        // Deleted since the read: its row keeps the name; the next run releases the hold.
        State::Absent | State::Deleted(_) => return refused(Reason::Skipped),
        State::Live(live) => live,
    };
    if renamed {
        // This hold is not its name's.
        return refused(Reason::Skipped);
    }
    match live.standing {
        // Never free a name while its account's window runs.
        Standing::AwaitingActivation(Window::Open) => refused(Reason::Skipped),
        Standing::AwaitingActivation(Window::Ended) => match remove {
            None => Decision::Need(Need::RemoveUnactivated),
            Some(false) => refused(Reason::Kept),
            Some(true) => Decision::Next(Transition {
                state: State::Absent,
                effects: Effects {
                    allowances: true,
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
const fn refused<'a>(reason: Reason) -> Decision<'a> {
    Decision::Refused(Refusal {
        reason,
        audits: Vec::new(),
    })
}

/// The product declined `action`: audited, nothing else written.
fn refused_by_product<'a>(action: AdminAction) -> Decision<'a> {
    Decision::Refused(Refusal {
        reason: Reason::ProductRefused,
        audits: vec![Audit::of(AccountEvent::AdministrationRefused(action))],
    })
}
