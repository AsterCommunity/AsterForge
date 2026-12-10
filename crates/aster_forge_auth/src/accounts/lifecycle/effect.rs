//! What follows a decision: a [`Transition`]'s [`Effects`], or a [`Refusal`] and its audits.
//!
//! [`Effects`] is laid out in the lock order (the account's row, its sessions, its second
//! factors, its allowances, its links, the product's rows, the audits, the end), so a transition
//! cannot ask for a write after a later stage's.

use aster_forge_validation::email::NormalizedEmail;
use aster_forge_validation::identity::username::Username;

use super::audit::AccountEvent;
use super::event::Need;
use super::state::{Password, State};
use crate::accounts::AccountStatus;
use crate::credentials::PasswordHash;

/// A decision of [`super::next`].
#[derive(Clone, Debug)]
#[must_use]
pub enum Decision<'a> {
    /// The event happens: the new state and what follows.
    Next(Transition<'a>),
    /// The event doesn't happen: why, and the audits written anyway.
    Refused(Refusal),
    /// The decision depends on a fact the flow learns next.
    Need(Need),
}

/// An event that happens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Transition<'a> {
    /// The state after it.
    pub state: State,
    /// What follows, in the lock order.
    pub effects: Effects<'a>,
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
    /// A batch names one kind of change twice, or disables together with a temporary password.
    ConflictingChanges,
    /// The product declined.
    ProductRefused,
    /// Every change finds the account so already.
    NothingToDo,
    /// A rename's name is taken.
    UsernameTaken,
    /// An email change's address is another live account's.
    EmailTaken,
    /// A rename of an account inside its registration window.
    AwaitsActivation,
    /// The account takes no such change: a temporary password for an account that stays
    /// disabled.
    NotForThisAccount,
    /// The name was released before.
    AlreadyReleased,
    /// Nothing to do now: the hold isn't this account's any more, or its window runs, or the
    /// account was deleted meanwhile; a later run decides.
    Skipped,
    /// The product keeps the account that never activated.
    Kept,
    /// No such account (a live one, or for [`super::Event::ReleaseName`] a deleted one).
    NoAccount,
}

/// What a transition writes, in the lock order: each field at its stage, in the order the
/// fields are declared.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Effects<'a> {
    /// The account's row, in order.
    pub writes: Vec<Write<'a>>,
    /// The account's sessions end: deleted at the account stage, before the row's writes, or
    /// ended (the version moves) after the second factors.
    pub sessions: Option<Sessions>,
    /// The account's second factors are removed. An administrator's removal is a [`Need`] too:
    /// whether it removed any decides the rest, so the flow writes the row, removes them, and
    /// asks again before the rest.
    pub second_factors: bool,
    /// Every allowance slot of the account (not of its address) is deleted.
    pub allowances: bool,
    /// Links and codes of the account end, in order.
    pub links: Vec<Links>,
    /// The product's hooks, in order.
    pub hooks: Vec<Hook>,
    /// Audit entries, each with its notice, in order.
    pub audits: Vec<Audit>,
    /// How the account's row ends the transition.
    pub end: End,
}

/// A write of the account's row: exactly what the store writes, nothing it decides itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Write<'a> {
    /// A password change is due: the password becomes `to` (`Temporary`, or `NoneMustChange` for
    /// an account without one).
    RequirePasswordChange {
        /// The password after it.
        to: Password,
    },
    /// A temporary password: set, a change due.
    TemporaryPassword(&'a PasswordHash),
    /// Active or disabled.
    Status(AccountStatus),
    /// Assumed, out of its registration window.
    Activate,
    /// Another name (claimed already, by the [`Need::ClaimName`]).
    Rename(&'a Username),
    /// Another address, nothing pending, with the standing it gets.
    Email {
        /// The address.
        address: &'a NormalizedEmail,
        /// Its standing.
        standing: AddressStanding,
    },
    /// The access review is done.
    FinishAccessReview,
}

/// The standing a new address gets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AddressStanding {
    /// Its mailbox confirmed it: proven now.
    Proven,
    /// Assumed (an administrator can waive the proof, not supply it).
    Assumed,
    /// The account awaits activation and keeps that standing, and its window.
    KeepAwaiting,
}

/// Which sessions end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sessions {
    /// Every session and every pending sign-in: the session version moves.
    Every,
    /// Every session row and pending sign-in deleted (a deletion: the version stays).
    Delete,
}

/// Which links end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Links {
    /// The reset link.
    PasswordReset,
    /// The email change's link.
    EmailChange,
    /// Every link and code of the account, of every purpose.
    All,
}

/// A product hook.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hook {
    /// `remove_credentials_in`: what gives access without a sign-in.
    RemoveCredentials,
    /// `account_deleted_in`.
    AccountDeleted,
}

/// An audit entry, with the notice mailed under the same key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Audit {
    /// The event.
    pub event: AccountEvent,
    /// The notice, if one goes with it.
    pub notice: Option<Notice>,
}

/// A notice mailed with an audit entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Notice {
    /// "Your password changed", to the address as written.
    PasswordChanged,
    /// "Your second factor was removed", to the address as written.
    SecondFactorRemoved,
    /// "Your address changed", to the address the account had before the event.
    EmailChanged,
}

/// How the account's row ends a transition, after everything else.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum End {
    /// The account stays, still locked.
    #[default]
    Keep,
    /// The account stays; the registration hold of its name is deleted.
    ReleaseHold,
    /// Marked deleted: everything but the name cleared, the name kept or released.
    MarkDeleted {
        /// Whether the name is released (`~<id>`).
        release_name: bool,
    },
    /// A deleted account's name released.
    ReleaseName,
    /// The row deleted for good (an account that never activated), then its name's hold.
    Remove,
}

impl Audit {
    /// An audit entry without a notice.
    #[must_use]
    pub const fn of(event: AccountEvent) -> Self {
        Self {
            event,
            notice: None,
        }
    }
}

impl Effects<'_> {
    /// Whether nothing but audits (and their notices) is written.
    #[must_use]
    pub fn audits_only(&self) -> bool {
        self.writes.is_empty()
            && self.sessions.is_none()
            && !self.second_factors
            && !self.allowances
            && self.links.is_empty()
            && self.hooks.is_empty()
            && self.end == End::Keep
    }
}
