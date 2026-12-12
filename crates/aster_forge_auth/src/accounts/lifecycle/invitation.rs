//! An invitation's lifecycle (#683): its [`State`], the [`Event`]s that change it, and the only
//! transition function, [`next`]. Pure, as the account's [`super::next`] is: the invitation flows
//! (`AccountFlows::issue_invitation_in`, `revoke_invitation_in`, `accept_invitation_in`) lock the
//! row, read its state, ask [`next`] and write what it decided; none decides by itself.
//!
//! An invitation is no account: what accepting one does to the account (its creation, the
//! address proven) is the account lifecycle's [`super::Event::AcceptInvitation`]. This machine
//! decides only the invitation row and its link.
//!
//! The crate's documentation page shows every state × event, rendered from [`next`] (a test
//! keeps the page equal to the code); there is no second copy of the table.

use chrono::{DateTime, Utc};

use super::{AccountEvent, AdminAction, Ask, Audit, Permission};

#[cfg(all(test, feature = "flows"))]
pub(super) mod tests;

/// An invitation as the lifecycle sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum State {
    /// No invitation yet: before an issue.
    Absent,
    /// Issued, its link live.
    Pending,
    /// Issued, and its lifetime ended (at or before the moment the state was judged at) before
    /// anyone accepted it.
    Expired,
    /// Accepted: an account was created with it.
    Accepted,
    /// Revoked by an administrator, or superseded by a newer invitation to its address.
    Revoked,
}

impl State {
    /// The state of a stored invitation: `ended` is how it ended (`None` while it runs), judged
    /// at `now` against its `expires_at`.
    pub(crate) fn of(ended: Option<Ended>, expires_at: DateTime<Utc>, now: DateTime<Utc>) -> Self {
        match ended {
            Some(Ended::Accepted) => Self::Accepted,
            Some(Ended::Revoked) => Self::Revoked,
            None if expires_at <= now => Self::Expired,
            None => Self::Pending,
        }
    }

    /// A stable `snake_case` name for logs and an administrator's list.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Absent => "absent",
            Self::Pending => "pending",
            Self::Expired => "expired",
            Self::Accepted => "accepted",
            Self::Revoked => "revoked",
        }
    }
}

/// How a stored invitation ended: what the row records (an expiry is judged, not stored).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ended {
    /// Accepted.
    Accepted,
    /// Revoked or superseded.
    Revoked,
}

/// What happens to an invitation. The facts an issue depends on start unanswered; [`next`] asks
/// for each ([`Need`]) in order, and the flow answers it in the event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// An administrator invites an address: a new invitation.
    Issue {
        /// The product's `may_administer_in` (`AdminRequest::Invite`), asked first.
        allowed: Option<Permission>,
        /// Who has the address, read after the address's allowance.
        address: Option<AddressOwner>,
    },
    /// A newer invitation to the same address replaces this one.
    Supersede,
    /// An administrator revokes it.
    Revoke,
    /// Its invitee accepts it (the account lifecycle creates the account).
    Accept,
}

/// Who has an address an invitation is issued to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AddressOwner {
    /// No live account.
    Nobody,
    /// A live account: it signs in, or resets its password.
    LiveAccount,
}

/// What a transition writes, in order: the invitation's row first, then its link, then the mail
/// (the lock order: the row, the tokens, the outbox).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effect {
    /// The row inserted, pending.
    Insert,
    /// The row ended, as the transition's state says.
    End,
    /// A link issued for it, and mailed to its address.
    MailLink,
    /// Its link revoked.
    RevokeLink,
    /// Its link consumed.
    ConsumeLink,
}

/// An event that happens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Transition {
    /// The state after it.
    pub state: State,
    /// What follows, in order.
    pub effects: Vec<Effect>,
}

/// What [`next`] decides, as the account lifecycle's [`super::Decision`].
#[derive(Debug)]
pub enum Decision<'e> {
    /// The event happens: the new state and what follows.
    Next(Transition),
    /// The event doesn't happen: why, and the audits written anyway.
    Refused(Refusal),
    /// The decision depends on a fact the flow learns next: answer it, and decide again.
    Need(Need<'e>),
}

/// What an issue waits for, with the event's slot for the answer.
#[derive(Debug)]
pub enum Need<'e> {
    /// The product's `may_administer_in` (`AdminRequest::Invite`).
    MayInvite(Ask<'e, Permission>),
    /// Who has the address (after the flow took the address's allowance).
    AddressOwner(Ask<'e, AddressOwner>),
}

/// An event that doesn't happen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    /// Why.
    pub reason: Reason,
    /// The audits written anyway: a refusal writes nothing else.
    pub audits: Vec<Audit>,
}

/// Why an event doesn't happen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    /// The product declined to invite.
    ProductRefused,
    /// A live account has the address.
    EmailTaken,
    /// The invitation exists already: an issue makes a new one.
    Exists,
    /// The invitation is not pending (expired, accepted, revoked, or none).
    NotPending,
}

/// What `event` does to an invitation in `state`: a transition, a refusal, or the fact it still
/// needs, with the event's slot for the answer. Pure: no clock, no database.
pub fn next(state: State, event: &mut Event) -> Decision<'_> {
    match (state, event) {
        (State::Absent, Event::Issue { allowed, address }) => match (*allowed, *address) {
            (None, _) => Decision::Need(Need::MayInvite(Ask::new(allowed))),
            (Some(Permission::Refused), _) => Decision::Refused(Refusal {
                reason: Reason::ProductRefused,
                audits: vec![Audit::of(AccountEvent::AdministrationRefused(
                    AdminAction::Invite,
                ))],
            }),
            (Some(Permission::Allowed), None) => {
                Decision::Need(Need::AddressOwner(Ask::new(address)))
            }
            (Some(Permission::Allowed), Some(AddressOwner::LiveAccount)) => {
                refused(Reason::EmailTaken)
            }
            (Some(Permission::Allowed), Some(AddressOwner::Nobody)) => Decision::Next(Transition {
                state: State::Pending,
                effects: vec![Effect::Insert, Effect::MailLink],
            }),
        },
        (_, Event::Issue { .. }) => refused(Reason::Exists),
        (State::Pending, Event::Supersede | Event::Revoke) => Decision::Next(Transition {
            state: State::Revoked,
            effects: vec![Effect::End, Effect::RevokeLink],
        }),
        (State::Pending, Event::Accept) => Decision::Next(Transition {
            state: State::Accepted,
            effects: vec![Effect::End, Effect::ConsumeLink],
        }),
        (
            State::Absent | State::Expired | State::Accepted | State::Revoked,
            Event::Supersede | Event::Revoke | Event::Accept,
        ) => refused(Reason::NotPending),
    }
}

/// A refusal for `reason` that audits nothing.
const fn refused<'e>(reason: Reason) -> Decision<'e> {
    Decision::Refused(Refusal {
        reason,
        audits: Vec::new(),
    })
}
