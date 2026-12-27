//! The account's state: every stored dimension a transition reads, as one value.

use chrono::{DateTime, Utc};

use super::effect::ResetCredentials;
use super::event::PasswordChangeDue;
use crate::accounts::{Account, AccountStatus, EmailStanding};
use crate::tokens::Restriction;

/// An account as the lifecycle sees it: none yet, live, or deleted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum State {
    /// No account: before a creation, or a name whose account is gone.
    Absent,
    /// A live account.
    Live(Live),
    /// A deleted account: only its name is left.
    Deleted(DeletedName),
}

/// What a deleted account keeps.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DeletedName {
    /// Its name stays reserved (the row keeps it).
    Reserved,
    /// Its name was released (`~<id>`).
    Released,
}

/// A live account's dimensions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Live {
    /// Whether an administrator lets it be used.
    pub status: AccountStatus,
    /// Who stands behind its address, with the registration window of one awaiting activation.
    pub standing: Standing,
    /// Its local password.
    pub password: Password,
    /// Whether an email change awaits confirmation.
    pub email_change: EmailChange,
    /// Whether its access review is due.
    pub access_review: AccessReview,
}

/// Whether a live account's email change awaits confirmation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EmailChange {
    /// None.
    None,
    /// A new address awaits its owner's confirmation.
    Pending,
}

/// Whether a live account's access review is due.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AccessReview {
    /// Not due: its sessions are not restricted to it.
    Done,
    /// Due: its sessions are restricted to it (`Restriction::ReviewAccess`).
    Due,
}

/// [`EmailStanding`] with the registration window an account awaiting activation has, judged at
/// one moment (the lock's).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Standing {
    /// Registered and not activated yet.
    AwaitingActivation(Window),
    /// Nobody ever vouched for the address.
    Unchecked,
    /// The instance's rules accepted the address without a mail to it.
    Assumed,
    /// The owner proved the address.
    Proven,
}

/// The registration window of an account awaiting activation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Window {
    /// It runs.
    Open,
    /// It ended (at or before the moment the state was judged at).
    Ended,
    /// None: an imported account awaiting activation.
    None,
}

/// The local password, with whether a change is due.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Password {
    /// No local password.
    None,
    /// A password, no change due.
    Set,
    /// A password, and a change due (`Restriction::MustChangePassword`).
    Temporary,
    /// No password, yet a change due: an import or a required change of a passwordless account
    /// leaves it so.
    NoneMustChange,
}

impl Password {
    /// A stored hash or none, no change due yet ([`Self::with_change`] makes one due).
    pub(crate) const fn of<T>(hash: Option<&T>) -> Self {
        if hash.is_some() {
            Self::Set
        } else {
            Self::None
        }
    }

    /// This password, with a change due or not: the password itself stays, set or not.
    pub(crate) const fn with_change(self, due: PasswordChangeDue) -> Self {
        match (self.is_set(), due) {
            (false, PasswordChangeDue::Waived) => Self::None,
            (true, PasswordChangeDue::Waived) => Self::Set,
            (true, PasswordChangeDue::Required) => Self::Temporary,
            (false, PasswordChangeDue::Required) => Self::NoneMustChange,
        }
    }

    /// Whether a change is due.
    #[must_use]
    pub const fn must_change(self) -> bool {
        matches!(self, Self::Temporary | Self::NoneMustChange)
    }

    /// Whether a local password is set.
    #[must_use]
    pub const fn is_set(self) -> bool {
        matches!(self, Self::Set | Self::Temporary)
    }
}

/// The one rule for a new session's restriction: a due password change first, then a due access
/// review. [`Live::restriction`] and the session store (which reads it off an `Account`) both
/// ask it.
pub(crate) const fn restriction(password: Password, review: AccessReview) -> Restriction {
    if password.must_change() {
        Restriction::MustChangePassword
    } else if matches!(review, AccessReview::Due) {
        Restriction::ReviewAccess
    } else {
        Restriction::None
    }
}

impl AccessReview {
    /// `account`'s.
    pub(crate) const fn of(account: &Account) -> Self {
        if account.access_review_due() {
            Self::Due
        } else {
            Self::Done
        }
    }
}

impl Live {
    /// `account`'s dimensions, its window judged at `now` (the lock's time, or for a check before
    /// the lock, the time it is made at).
    #[must_use]
    pub fn of(account: &Account, now: DateTime<Utc>) -> Self {
        let standing = match account.standing() {
            EmailStanding::AwaitingActivation => {
                Standing::AwaitingActivation(match account.registration_expires_at() {
                    None => Window::None,
                    Some(end) if end <= now => Window::Ended,
                    Some(_) => Window::Open,
                })
            }
            EmailStanding::Unchecked => Standing::Unchecked,
            EmailStanding::Assumed => Standing::Assumed,
            EmailStanding::Proven { .. } => Standing::Proven,
        };
        Self {
            status: account.status(),
            standing,
            password: account.password,
            email_change: if account.has_pending_email() {
                EmailChange::Pending
            } else {
                EmailChange::None
            },
            access_review: AccessReview::of(account),
        }
    }

    /// What a password reset of the account does with what gives access without a sign-in: kept
    /// when its address is proven or assumed, else removed. The reset
    /// ([`super::Event::ConfirmReset`]) decides by it, and the reset page shows it before the
    /// form.
    #[must_use]
    pub fn reset_credentials(&self) -> ResetCredentials {
        if matches!(self.standing, Standing::Proven | Standing::Assumed) {
            ResetCredentials::Kept
        } else {
            ResetCredentials::Removed
        }
    }

    /// Whether the account may sign in and keep sessions: active, and not awaiting activation.
    #[must_use]
    pub const fn may_sign_in(&self) -> bool {
        matches!(self.status, AccountStatus::Active)
            && !matches!(self.standing, Standing::AwaitingActivation(_))
    }

    /// The restriction of a session issued now: a due password change first, then a due access
    /// review.
    #[must_use]
    pub const fn restriction(&self) -> Restriction {
        restriction(self.password, self.access_review)
    }

    /// Whether the account awaits activation with a registration window, running or ended (an
    /// imported account has none). It stays `true` once the window ends ([`Window::Ended`]):
    /// the account keeps waiting until an activation ends the wait or the upkeep removes it.
    #[must_use]
    pub const fn registration_pending(&self) -> bool {
        matches!(
            self.standing,
            Standing::AwaitingActivation(Window::Open | Window::Ended)
        )
    }
}
