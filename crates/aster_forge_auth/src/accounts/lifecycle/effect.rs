//! What follows a decision: a [`Transition`]'s [`Effects`], or a [`Refusal`] and its audits.
//!
//! [`Effects`] is laid out in the lock order (the account's row, its sessions, its second
//! factors, its allowances, the link the event came by, its links, the product's rows, the
//! audits, the end), so a transition cannot ask for a write after a later stage's.

use aster_forge_validation::email::NormalizedEmail;
use aster_forge_validation::identity::username::Username;

use super::audit::AccountEvent;
use super::event::{MailedLink, Need};
use super::state::{DeletedName, Password, Standing, State};
use crate::accounts::AccountStatus;
use crate::credentials::PasswordHash;

/// A decision of [`super::next`] on an event it borrows for `'e` (a [`Need`] holds the slot
/// of its answer), whose changes live for `'a`.
#[derive(Debug)]
#[must_use]
pub enum Decision<'e, 'a> {
    /// The event happens: the new state and what follows.
    Next(Transition<'a>),
    /// The event doesn't happen: why, and the audits written anyway.
    Refused(Refusal),
    /// The decision depends on a fact the flow learns next: answer it, and decide again.
    Need(Need<'e, 'a>),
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
    /// The link the event came by doesn't take the account now: its address isn't the
    /// account's, password sign-in is off, or the account is disabled or past its registration
    /// window ([`super::Event::ConfirmReset`]); or, for an activation, the account no longer
    /// awaits it, its window ended (47, #676 Q4), or its session version moved since the
    /// password passed ([`super::Event::ConfirmActivation`]).
    LinkNotValid,
    /// The product declined.
    ProductRefused,
    /// The account's state takes no such mail ([`super::Event::Deliver`]): a reset for an
    /// account that is not active, an activation for one that does not await it, or any mail
    /// for an account past its registration window (its removal waits).
    NotEligible,
    /// Every change finds the account so already.
    NothingToDo,
    /// A resend of a pending email change whose stored link no longer binds the address the
    /// account has — the confirmed address the change was asked from moved since, or the link
    /// carries no binding: its link confirms nothing, so there is nothing to mail again. The
    /// change stays pending; nothing is written.
    NothingToMail,
    /// A rename's name is taken.
    UsernameTaken,
    /// An email change's address is another live account's.
    EmailTaken,
    /// A rename of an account inside its registration window, or a provider's proof of an
    /// address awaiting activation (only the activation link or a reset ends that wait).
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
    /// A creation ([`super::Event::Create`]) of an account that is there already.
    AccountExists,
    /// A registration ([`super::Event::Register`]) while the policy lets no account sign in with
    /// a password.
    PasswordSignInOff,
    /// The account may not sign in (disabled, or awaiting activation): a sign-in
    /// ([`super::Event::SignIn`]) opens no session, and an event its owner makes in a session
    /// ([`super::Event::FinishAccessReview`]) has no session to go on.
    MayNotSignIn,
    /// A sign-in other than the password reset's while the access review that reset made due
    /// runs ([`super::Event::SignIn`]): until the review is finished, the reset's session is the
    /// only one the account has. Finish the review in it, or reset the password again. Also the
    /// answer to finishing the review ([`super::Event::FinishAccessReview`]) in a session the
    /// reset did not open ([`super::SessionOrigin::SignIn`]): such a session cannot exist while
    /// the review is due (that sign-in was refused, and the reset ended every earlier session),
    /// so the flow takes it for a Forge bug (`FlowError::LifecycleMismatch`).
    AccessReviewInProgress,
}

/// What a transition writes, in the lock order: each field at its stage, in the order the
/// fields are declared.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Effects<'a> {
    /// The account's row, in order.
    pub writes: Vec<Write<'a>>,
    /// The account's sessions end: deleted at the account stage, before the row's writes;
    /// ended but the one the event came in, which is carried over, at the account stage after
    /// the row's writes; or ended (the version moves) after the second factors.
    pub sessions: Option<Sessions>,
    /// The account's second factors: kept, to remove, or already removed by the flow.
    pub second_factors: FactorRemoval,
    /// The product's legacy recovery codes (feature `legacy-recovery-codes`), deleted at the
    /// `Mfa` stage through the product's hook.
    #[cfg(feature = "legacy-recovery-codes")]
    pub legacy_recovery_codes: LegacyRecoveryCodesRemoval,
    /// The account's allowance slots (not its address's).
    pub allowances: Allowances,
    /// The link the event came by is spent: first at the link stage, so one spent meanwhile
    /// rolls everything back.
    pub spend_link: Option<MailedLink<'a>>,
    /// Links and codes of the account end, in order, after the spent one.
    pub links: Vec<Links>,
    /// The product's hooks, in order.
    pub hooks: Vec<Hook<'a>>,
    /// Whether the account purge is queued, after the product's hooks.
    pub purge: Purge,
    /// Audit entries, each with its notice, in order.
    pub audits: Vec<Audit>,
    /// How the account's row ends the transition.
    pub end: End,
}

/// What a transition does with the account's second factors.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FactorRemoval {
    /// They stay.
    #[default]
    Keep,
    /// The executor removes them, after the account's row (a deletion).
    Remove,
    /// The flow removed them already, answering [`Need::RemoveSecondFactors`] (an
    /// administrator's removal: whether it removed any decides the rest, so the flow writes the
    /// row, removes them, and asks again); the executor doesn't remove them again.
    Removed,
}

/// What a transition does with the product's legacy recovery codes (feature
/// `legacy-recovery-codes`).
#[cfg(feature = "legacy-recovery-codes")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LegacyRecoveryCodesRemoval {
    /// They stay.
    #[default]
    Keep,
    /// The executor deletes them through the product's
    /// [`LegacyRecoveryCodes`](crate::mfa::LegacyRecoveryCodes) hook at the `Mfa` stage.
    Delete,
}

/// What a transition does with the account's allowance slots (not its address's).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Allowances {
    /// They stay.
    #[default]
    Keep,
    /// Every one is deleted.
    Delete,
    /// The account's slots of this purpose are cleared: what the event came by ends what
    /// limited its mails.
    Clear(Purpose),
}

/// The purposes of the mailed links and of their allowances the lifecycle names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Purpose {
    /// The password reset's.
    PasswordReset,
    /// The activation's.
    Activation,
    /// The email change's.
    EmailChange,
}

/// A write of the account's row: exactly what the store writes, nothing it decides itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Write<'a> {
    /// The account's row inserted, with the creation's name, address, password and initial
    /// status: the first write of a creation, which gives the lock every later one takes.
    Create {
        /// The standing it is inserted with: assumed, or awaiting activation in a window that
        /// runs (a registration that mails its activation).
        standing: Standing,
        /// Whether a change of the password is due (`Temporary`), or not (`Set`).
        must_change_password: bool,
        /// Whether the account is active or disabled at creation.
        status: AccountStatus,
    },
    /// A password change made due or waived: the password becomes `to`, which differs from it
    /// only in whether a change is due (`Temporary` or `NoneMustChange` when required, `Set` or
    /// `None` when waived).
    PasswordDue {
        /// The password after it.
        to: Password,
    },
    /// A temporary password: set, a change due.
    TemporaryPassword(&'a PasswordHash),
    /// The owner's own new password: set, no change due.
    Password(&'a PasswordHash),
    /// A password reset by a mailed link: the password set, no change due, no email change
    /// pending, the address proven (the mail proved it, which ends a registration window), and
    /// the access review due.
    Reset(&'a PasswordHash),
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
    /// The address an email change awaits confirmation for, or none (the change cancelled, or
    /// ended by a taken address).
    PendingEmail(Option<&'a NormalizedEmail>),
    /// The access review is done.
    FinishAccessReview,
    /// The address proven now: its mailbox confirmed it (an activation or invitation link, an
    /// email code to an assumed address, a provider's verified address), or an administrator
    /// asserted it ([`AdminChange::Prove`](super::event::AdminChange::Prove)).
    Prove,
    /// The address's proof withdrawn by an administrator
    /// ([`AdminChange::Unprove`](super::event::AdminChange::Unprove)): unchecked, the time of
    /// the proof cleared, the registration window (gone for a proven account) cleared again.
    Unprove,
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
    /// Every other session and every pending sign-in: the session version moves, and the
    /// session the event came in goes on at the new version with a new pair and the restriction
    /// the account has after the row's writes. Only an event made in a session has it, and only
    /// the executor that holds that session runs it.
    CarryOver,
    /// Every session row and pending sign-in deleted (a deletion: the version stays).
    Delete,
}

/// Which links end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Links {
    /// The account's link of this purpose.
    Of(Purpose),
    /// Every link and code of the account, of every purpose.
    All,
}

/// A product hook.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hook<'a> {
    /// `remove_credentials_in`: what gives access without a sign-in.
    RemoveCredentials,
    /// `account_deleted_in`.
    AccountDeleted,
    /// `account_recovered_in`: the product's own pending changes go, told what the reset did with
    /// its credentials.
    AccountRecovered(ResetCredentials),
    /// `account_created_in`: an external provider created the account; the product writes its
    /// profile row, with the provider's display name if it reported one (feature `external`).
    AccountCreated {
        /// The provider's display name.
        display_name: Option<&'a str>,
    },
}

/// What a password reset does with what gives access without a sign-in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResetCredentials {
    /// Kept: the address was proven or assumed.
    Kept,
    /// Removed (the address was neither proven nor assumed): Forge removed the account's external
    /// identities and the product's `AccountHooks::remove_credentials_in` ran first
    /// ([`Hook::RemoveCredentials`]).
    Removed,
}

/// Whether a transition queues the purge of the account's content
/// (`AccountPurge`, the task the product's `purge_deleted_in` runs in).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Purge {
    /// No purge.
    #[default]
    NotQueued,
    /// The purge is queued in the transition's transaction: it commits with the deletion, or
    /// neither does.
    Queue,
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
    /// Marked deleted: everything but the name cleared, the name kept or released (`~<id>`).
    MarkDeleted(DeletedName),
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
            && self.second_factors == FactorRemoval::Keep
            && self.keeps_legacy_recovery_codes()
            && self.allowances == Allowances::Keep
            && self.spend_link.is_none()
            && self.links.is_empty()
            && self.hooks.is_empty()
            && self.purge == Purge::NotQueued
            && self.end == End::Keep
    }

    /// Whether the product's legacy recovery codes stay (feature `legacy-recovery-codes`).
    #[cfg(feature = "legacy-recovery-codes")]
    const fn keeps_legacy_recovery_codes(&self) -> bool {
        matches!(self.legacy_recovery_codes, LegacyRecoveryCodesRemoval::Keep)
    }

    /// Whether the product's legacy recovery codes stay: always without the feature.
    #[cfg(not(feature = "legacy-recovery-codes"))]
    #[expect(
        clippy::unused_self,
        reason = "the feature build reads self; without the feature every effect keeps legacy codes"
    )]
    const fn keeps_legacy_recovery_codes(&self) -> bool {
        true
    }

    /// Whether every effect applies at whatever stage the account is held at: the row's writes
    /// (not the insert, which gives the lock), the product's hooks (not
    /// [`Hook::RemoveCredentials`], whose removal of the external identities takes the identity
    /// stage), and audits without a notice (whose outbox wake-up only a full run reports); no
    /// session, second factor, allowance, link, purge or end of the row. The check of the executor's `execute_at`, before it writes
    /// anything, and of the email-code proof, which has no executor.
    #[must_use]
    pub(crate) fn stay_at_stage(&self) -> bool {
        !self
            .writes
            .iter()
            .any(|write| matches!(write, Write::Create { .. }))
            && self.sessions.is_none()
            && self.second_factors == FactorRemoval::Keep
            && self.keeps_legacy_recovery_codes()
            && self.allowances == Allowances::Keep
            && self.spend_link.is_none()
            && self.links.is_empty()
            && !self.hooks.contains(&Hook::RemoveCredentials)
            && self.purge == Purge::NotQueued
            && self.audits.iter().all(|audit| audit.notice.is_none())
            && self.end == End::Keep
    }
}
