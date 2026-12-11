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

/// What happens to an invitation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// An administrator invites an address: a new invitation. `address` is who has the address
    /// now, by a read before the issue.
    Issue {
        /// Who has the address.
        address: AddressOwner,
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

/// Why an event doesn't happen. Nothing is written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    /// A live account has the address.
    EmailTaken,
    /// The invitation exists already: an issue makes a new one.
    Exists,
    /// The invitation is not pending (expired, accepted, revoked, or none).
    NotPending,
}

/// What `event` does to an invitation in `state`: a transition, or why not. Pure: no clock, no
/// database.
///
/// # Errors
///
/// The [`Reason`] the event doesn't happen.
pub fn next(state: State, event: Event) -> Result<Transition, Reason> {
    match (state, event) {
        (State::Absent, Event::Issue { address }) => match address {
            AddressOwner::Nobody => Ok(Transition {
                state: State::Pending,
                effects: vec![Effect::Insert, Effect::MailLink],
            }),
            AddressOwner::LiveAccount => Err(Reason::EmailTaken),
        },
        (_, Event::Issue { .. }) => Err(Reason::Exists),
        (State::Pending, Event::Supersede | Event::Revoke) => Ok(Transition {
            state: State::Revoked,
            effects: vec![Effect::End, Effect::RevokeLink],
        }),
        (State::Pending, Event::Accept) => Ok(Transition {
            state: State::Accepted,
            effects: vec![Effect::End, Effect::ConsumeLink],
        }),
        (
            State::Absent | State::Expired | State::Accepted | State::Revoked,
            Event::Supersede | Event::Revoke | Event::Accept,
        ) => Err(Reason::NotPending),
    }
}
