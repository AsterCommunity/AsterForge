//! What happens to an account: [`Event`], with the facts a decision needs ([`Need`]).

use aster_forge_validation::email::NormalizedEmail;
use aster_forge_validation::identity::username::Username;

use super::audit::AdminAction;
use crate::accounts::{AccountStatus, NewAccount};
use crate::credentials::NewPasswordHash;
use crate::verification::FoundLink;

/// A change of an account, or an attempt at one. The facts a decision needs that the account's
/// row doesn't hold (the product's answer, whether a name is free) are fields, unknown until the
/// flow learns them: [`super::next`] asks for each ([`Decision::Need`](super::Decision::Need)),
/// in the order the flow must learn them, and only when the decision depends on it.
#[derive(Clone, Debug)]
pub enum Event<'a> {
    /// An administrator, or the server's command line, creates an account
    /// (`AccountFlows::create_account_in`): from [`super::State::Absent`] only. The insert is the
    /// transition's write: the store answers a taken name or address there, without a read first.
    Create {
        /// The new account.
        new: &'a NewAccount<'a>,
        /// The product's `may_administer_in` (`AdminRequest::Create`).
        allowed: Option<Permission>,
    },
    /// The invitee of an invitation accepts it (`AccountFlows::accept_invitation_in`): a new
    /// account with the invited address and the password the invitee chose, from
    /// [`super::State::Absent`] only. Only the mail to the invited address carried the link, so
    /// opening it proved that mailbox: the address starts proven. The invitation itself has a
    /// lifecycle of its own ([`super::invitation`]).
    #[cfg(feature = "invitations")]
    AcceptInvitation,
    /// An external provider creates the account for an identity it reported (the external
    /// sign-in, `crate::external`), without a password, from [`super::State::Absent`] only;
    /// password sign-in on or off. Assumed, then proven at once when the provider is
    /// authoritative for the address's domain. [`PasswordChangeDue::Required`] makes a change of
    /// the password due at the first sign-in (`Password::NoneMustChange`; the account sets its
    /// first password through the own password change), [`PasswordChangeDue::Waived`] leaves it
    /// passwordless.
    #[cfg(feature = "external")]
    CreateThroughProvider {
        /// Whether the provider is authoritative for the address (else it reported the address
        /// verified, which assumes it).
        authoritative: bool,
        /// The provider's display name for the product's profile, if it reported one.
        display_name: Option<&'a str>,
        /// Whether a local password change is due at the first sign-in (the product's
        /// `FlowPolicy::with_external_password_change`).
        password_change: PasswordChangeDue,
    },
    /// A sign-in through a provider authoritative for the account's address, reporting it in this
    /// sign-in's claims (the silent proof, `crate::external`), under the account's lock.
    #[cfg(feature = "external")]
    ProveThroughProvider,
    /// A sign-in's email code mailed to the account's address passed the second-factor step
    /// (`MfaStore::second_factor_in`), under the account's lock: the code reached that mailbox.
    #[cfg(feature = "mfa")]
    ProveByEmailCode,
    /// A batch of administrative changes (`AccountFlows::administer_in`).
    Administer(AdminBatch<'a>),
    /// The owner changes their own password (`AccountFlows::change_password`), in the session the
    /// change came in, which the session lock judged live, after the current password was
    /// verified.
    ChangeOwnPassword {
        /// The new password, which met the policy.
        password: &'a NewPasswordHash,
    },
    /// The owner sets a new password by a mailed reset link
    /// (`AccountFlows::confirm_password_reset`), under the account's lock. The link's facts and
    /// the policy's are the flow's; the product's admission is asked ([`Need::Admits`]).
    ConfirmReset {
        /// The reset link it came by, spent by the reset.
        link: MailedLink<'a>,
        /// The new password, which met the policy, once hashed ([`Need::NewPasswordHash`]: a
        /// link the account no longer takes is refused before any hash).
        password: Option<&'a NewPasswordHash>,
        /// Whether the link's address is the account's now.
        address_matches: bool,
        /// Whether the policy lets accounts sign in with a password now (read under the lock: a
        /// link mailed before it was switched off stops working).
        password_sign_in: bool,
        /// The product's admission, once asked.
        admitted: Option<Permission>,
    },
    /// The owner activates the account by a mailed activation link and its password
    /// (`AccountFlows::confirm_activation`), under the account's lock. The link's facts are the
    /// flow's; the product's admission is asked ([`Need::Admits`]).
    ConfirmActivation {
        /// The activation link it came by, spent by the activation.
        link: MailedLink<'a>,
        /// Whether the link's address is the account's now.
        address_matches: bool,
        /// Whether the account's session version is the one the password passed at.
        version_matches: bool,
        /// The product's admission, once asked.
        admitted: Option<Permission>,
    },
    /// A wrong password on a live activation link (`AccountFlows::confirm_activation`), under the
    /// account's lock: audited only while the account would take the activation the link names
    /// (the rule [`Event::ConfirmActivation`] keeps), nothing written otherwise.
    FailActivation {
        /// Whether the link's address is the account's now.
        address_matches: bool,
    },
    /// A queued mail of `delivery` goes out to the account (the account flows' delivery), under
    /// the account's lock: whether the account's state takes it, and the product's admission
    /// ([`Need::Admits`]). The allowance, the link and the mail are the delivery's own, not the
    /// account's state: a transition writes nothing.
    Deliver {
        /// What is mailed.
        delivery: Delivery,
        /// The product's admission, once asked.
        admitted: Option<Permission>,
    },
    /// Someone registers an account (`AccountFlows::register_in`): from
    /// [`super::State::Absent`] only. The insert is the transition's write, which answers a
    /// taken name or address (a taken address while awaiting activation holds the name and
    /// mails its owner, without an account).
    Register {
        /// Whether the account waits for its activation mail (else it is assumed).
        awaits_activation: bool,
        /// Whether the policy lets accounts sign in with a password now.
        password_sign_in: bool,
    },
    /// The owner asks to change their address to `address` (`AccountFlows::request_email_change`,
    /// `resend_email_change`), in a session of theirs. The product's admission of the address is
    /// asked ([`Need::AdmitsNewAddress`]). The allowances, the link and the mail are the
    /// request's own, not the account's state.
    RequestEmailChange {
        /// The new address.
        address: &'a NormalizedEmail,
        /// Whether it is the account's own address (asking to prove it).
        own: bool,
        /// A resend's fact: whether the stored link of the pending change still carries the
        /// binding — the confirmed address the change was asked from — as the address the
        /// account has now. `None` for a new request, which binds it as it asks.
        binding: Option<LinkBinding>,
        /// The product's admission of the address, once asked.
        admitted: Option<Permission>,
    },
    /// The owner cancels their pending email change (`AccountFlows::cancel_email_change`), in a
    /// session of theirs.
    CancelEmailChange,
    /// The owner confirms their pending email change by the mailed link
    /// (`AccountFlows::confirm_email_change`), in a session of theirs. The product's admission
    /// of the address is asked ([`Need::AdmitsNewAddress`]), then whether another live account
    /// has it ([`Need::CheckAddress`]).
    ConfirmEmailChange {
        /// The email change's link it came by, spent by the confirmation.
        link: MailedLink<'a>,
        /// The pending address, when it is the link's: none when nothing is pending or the link
        /// is for another address.
        address: Option<&'a NormalizedEmail>,
        /// The product's admission of the address, once asked.
        admitted: Option<Permission>,
        /// Whether another live account has the address, once asked.
        check: Option<AddressCheck>,
    },
    /// An administrator deletes the account (`AccountFlows::delete_account_in`).
    Delete {
        /// What happens to its name.
        name: NameAfterDeletion,
        /// The product's `may_administer_in` (`AdminRequest::Delete`).
        allowed: Option<Permission>,
    },
    /// An administrator releases a deleted account's name
    /// (`AccountFlows::release_deleted_name_in`).
    ReleaseName {
        /// The product's `may_administer_in` (`AdminRequest::ReleaseName`).
        allowed: Option<Permission>,
    },
    /// The upkeep removes an expired registration hold
    /// (`AccountFlows::delete_unactivated`): the state is the account the hold's
    /// name named, locked, or [`super::State::Absent`].
    RemoveUnactivated {
        /// Whose the hold's name is, as the read before the lock and the lock found it.
        holder: Holder,
        /// The product's `remove_unactivated_in`.
        remove: Option<ExpiredRegistration>,
    },
    /// The account's owner finishes the access review in a session
    /// (`AccountFlows::finish_access_review`): only the session the password reset opened may.
    /// The other way a review ends is an administrator's [`AdminChange::TemporaryPassword`] or
    /// required [`AdminChange::PasswordChange`].
    FinishAccessReview {
        /// How the session it is asked in was opened, as its row says under the account's lock.
        session: SessionOrigin,
    },
    /// A first factor asks to open a session (`AccountStore::lock_first_factor`), or a pending
    /// sign-in is continued to its second factor (`AccountStore::continue_sign_in`): while the
    /// access review a password reset made due runs, only the reset's sign-in may.
    SignIn {
        /// How the sign-in was started: its first factor's, or its pending row's.
        origin: SessionOrigin,
    },
}

/// How a browser session was opened, kept on its row (and on a sign-in waiting for its second
/// factor): by a sign-in, or by the first factor a password reset gave
/// (`ResetDone::first_factor`). While the access review that reset made due runs, only the
/// latter signs in ([`Event::SignIn`]) and only its session finishes the review
/// ([`Event::FinishAccessReview`]). A second reset moves the session version, so the sessions an
/// earlier reset opened end with it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SessionOrigin {
    /// A sign-in: a password, a passkey, an external provider.
    SignIn,
    /// The first factor of a password reset.
    PasswordReset,
}

/// The mailed link an event came by (a reset's, an activation's), as the account flows found it
/// before the lock. Opaque: only the flows find one, and the executor spends it
/// ([`super::Effects::spend_link`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MailedLink<'a>(pub(crate) &'a FoundLink);

/// What a delivery mails ([`Event::Deliver`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Delivery {
    /// A password reset link.
    PasswordReset,
    /// An activation link.
    Activation,
    /// The notice that a registration named the account's address.
    AddressTaken,
}

/// A product's answer to whether an administrative request may be made
/// (`AccountHooks::may_administer_in`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Permission {
    /// The request (a creation, a change, a deletion, a name's release) may be made.
    Allowed,
    /// The product refuses it: the refusal is audited.
    Refused,
}

/// A product's answer for an account whose registration window ended unactivated
/// (`AccountHooks::remove_unactivated_in`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExpiredRegistration {
    /// The account is removed and its name's hold released.
    Remove,
    /// The account stays (and keeps its hold).
    Keep,
}

/// Whose an expired registration hold's name is: what the upkeep's read before the lock found,
/// and whether the account the lock found still has the name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Holder {
    /// The read found no live account with the name (the state is
    /// [`super::State::Absent`]).
    None,
    /// The read found a live account with the name, and the lock found it (or found it gone:
    /// deleted meanwhile) still named so.
    Named,
    /// The account the read found has another name at the lock: this hold is not its name's.
    Renamed,
}

/// Whether removing an account's second factors removed any.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SecondFactorsRemoval {
    /// It had some, and they are removed.
    Removed,
    /// It had none.
    NoneFound,
}

/// The slot of an [`Event`] a [`Need`] asks the flow to fill: answer it, and decide again.
/// Only [`super::next`] makes one, borrowing the exact slot of the event it decides, so an
/// answer can't go to another change, another event, or be of the wrong kind.
#[derive(Debug)]
pub struct Ask<'e, T>(&'e mut Option<T>);

impl<'e, T> Ask<'e, T> {
    pub(super) const fn new(slot: &'e mut Option<T>) -> Self {
        Self(slot)
    }

    /// Answers the question: the event holds `value` for the next decision.
    pub fn answer(self, value: T) {
        *self.0 = Some(value);
    }
}

/// What a decision waits for, with the event's slot for the answer ([`Ask`]): learn it, answer,
/// and decide again.
#[derive(Debug)]
pub enum Need<'e, 'a> {
    /// The product's `may_administer_in` (`AdminRequest::Change`) for `change`, one of the batch's.
    MayAdminister {
        /// The change.
        change: &'a AdminChange<'a>,
        /// The answer's slot.
        ask: Ask<'e, Permission>,
    },
    /// Claim `username`, a rename's (a registration's claim: it locks the name's hold row), and
    /// tell whether it is taken.
    ClaimName {
        /// The new name.
        username: &'a Username,
        /// The answer's slot.
        ask: Ask<'e, NameClaim>,
    },
    /// Whether `address`, an email change's, is the account's own, else whether another live
    /// account has it, by a locking read.
    CheckAddress {
        /// The new address.
        address: &'a NormalizedEmail,
        /// The answer's slot.
        ask: Ask<'e, AddressCheck>,
    },
    /// Remove the account's second factors and tell whether there were any. Asked only once
    /// nothing can refuse the batch any more.
    RemoveSecondFactors(Ask<'e, SecondFactorsRemoval>),
    /// The product's `may_administer_in` (`AdminRequest::Create`).
    MayCreate(Ask<'e, Permission>),
    /// The product's `may_administer_in` (`AdminRequest::Delete`).
    MayDelete(Ask<'e, Permission>),
    /// The product's `may_administer_in` (`AdminRequest::ReleaseName`).
    MayReleaseName(Ask<'e, Permission>),
    /// The product's `remove_unactivated_in`.
    RemoveUnactivated(Ask<'e, ExpiredRegistration>),
    /// The product's profile of the account (`lock_profile_in`: none refuses) and its admission
    /// of the event's mail flow (`admits_in`).
    Admits(Ask<'e, Permission>),
    /// The new password, checked against the policy and hashed: asked once nothing else refuses
    /// the reset, so a dead link costs no hash ([`Event::ConfirmReset`]).
    NewPasswordHash(Ask<'e, &'a NewPasswordHash>),
    /// The product's `admits_new_address_in` for `address`, an email change's
    /// ([`Event::ConfirmEmailChange`]).
    AdmitsNewAddress {
        /// The new address.
        address: &'a NormalizedEmail,
        /// The answer's slot.
        ask: Ask<'e, Permission>,
    },
}

/// A batch of administrative changes and what the flow learned about each.
#[derive(Clone, Debug)]
pub struct AdminBatch<'a> {
    pub(super) changes: &'a [AdminChange<'a>],
    /// One for each change, in the changes' order.
    pub(super) facts: Vec<ChangeFacts>,
    pub(super) second_factors: Option<SecondFactorsRemoval>,
}

/// What the flow learned about one change of a batch.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct ChangeFacts {
    pub(super) allowed: Option<Permission>,
    /// A rename's.
    pub(super) claim: Option<NameClaim>,
    /// An email change's.
    pub(super) address: Option<AddressCheck>,
}

/// What a rename's claim of its name found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NameClaim {
    /// The account already has the name.
    Same,
    /// A registration holds it, or another account (live or deleted) has it.
    Taken,
    /// Claimed for this account.
    Free,
}

/// What an email change's check of its address found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AddressCheck {
    /// The account already has the address.
    Same,
    /// Another live account has it.
    Taken,
    /// Free.
    Free,
}

/// Whether a pending email change's stored link still binds the address the account has: a
/// resend's fact ([`Event::RequestEmailChange`], [`LinkBinding::Moved`] refuses it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkBinding {
    /// The stored link's binding is the account's address: the change may be mailed again.
    Current,
    /// The stored link has no binding, or another address's: its link confirms nothing, so
    /// there is nothing to mail again.
    Moved,
}

impl<'a> AdminBatch<'a> {
    /// `changes`, nothing learned yet.
    #[must_use]
    pub fn new(changes: &'a [AdminChange<'a>]) -> Self {
        Self {
            changes,
            facts: vec![ChangeFacts::default(); changes.len()],
            second_factors: None,
        }
    }

    /// The changes.
    #[must_use]
    pub const fn changes(&self) -> &'a [AdminChange<'a>] {
        self.changes
    }
}

/// An administrative change of an account, for `AccountFlows::administer_in`. Exhaustive: the
/// product's `may_administer_in` matches every change, so a new one is a compile error there, not
/// a change it allows unread.
#[derive(Clone, Copy, Debug)]
pub enum AdminChange<'a> {
    /// Whether a password change is due, as the administrator sets it (#720): see
    /// [`PasswordChangeDue`]. When it writes, the account is signed out everywhere (its session
    /// version moves); a waiver with no change due writes nothing. Requiring a change also ends a
    /// due access review (47, #1013), as a temporary password does, audited as
    /// `AccountEvent::AccessReviewFinished` with the administrator as the actor.
    PasswordChange(PasswordChangeDue),
    /// A temporary password the administrator chose, hashed outside the lock by the product's
    /// verifier (`CredentialVerifier::hash_new_password`,
    /// within the password limit a sign-in checks, so the account can't be locked by an over-long
    /// one): set, a password change due, signed out everywhere, every
    /// outstanding reset link ended, and the "password changed" notice mailed.
    /// [`OtherWaysIn::Remove`] also removes what gives access without a sign-in. The standing
    /// stays: an account awaiting activation still can't sign in, so batch
    /// [`AdminChange::Activate`] with it. A disabled account is refused.
    ///
    /// It also ends an access review a password reset made due (47, #689): the administrator
    /// vouches for the account, which signs in with the temporary password, restricted to the
    /// password change (`Restriction::MustChangePassword`), and not to the review. Audited as
    /// `AccountEvent::AccessReviewFinished` too, with the administrator as the actor. A product
    /// that lets only some administrators vouch so refuses the change for the others in
    /// `AccountHooks::may_administer_in` when the target's `Account::access_review_due()`. A
    /// required password change ends it too (47, #1013). Every other change that ends the
    /// sessions during a review leaves it due, and ends the reset's session with the rest: the
    /// owner resets the password again.
    TemporaryPassword(&'a NewPasswordHash, OtherWaysIn),
    /// Enabled or disabled: the session version moves; disabling ends every outstanding reset
    /// link. Already in that status: nothing to do.
    Status(AccountStatus),
    /// "Sign out everywhere": the session version moves.
    EndSessions,
    /// An account awaiting activation becomes assumed (an administrator waives the proof of the
    /// address) and leaves its registration window. Any other: nothing to do.
    Activate,
    /// The address is proven, as the administrator asserts: from any standing (an account
    /// awaiting activation leaves its wait and window, and an unchecked or assumed one keeps its
    /// access), `email_proven_at` stamped now. What a proof grants follows it: a password reset
    /// of the account then keeps what gives access without a sign-in. Already proven: nothing to
    /// do. The administrator's assertion is the product's to allow or refuse
    /// (`may_administer_in`); Forge writes what it says.
    Prove,
    /// The address's proof is withdrawn: the one proven standing becomes unchecked, the time of
    /// the proof cleared, every session ended and every outstanding reset and email-change link
    /// ended (a live link would prove the address again — a reset by its mail, a confirmation by
    /// its own —, and access built on the withdrawn proof stops at the next sign-in). Not
    /// proven: nothing to do. Never to an account awaiting activation: that
    /// standing would put a real account under the registration window upkeep's removal. What
    /// the unchecked standing answers is decided once, in
    /// [`Standing`](super::state::Standing): the account may sign in
    /// again (its product can disable it in the same batch), and a password reset removes what
    /// gives access without a sign-in, then proves the address again by the mail that carried
    /// the link.
    Unprove,
    /// The account's second factors are removed (its TOTP secret, an enrolment, its recovery
    /// codes), the session version moves and a notice is mailed. None: nothing to do.
    RemoveSecondFactor,
    /// Another username, claimed exactly as a registration claims one: a name another account
    /// (live or deleted) has, or a registration holds, is taken. An account awaiting activation
    /// is not renamed (its name is held for its registration window): activate it first.
    Rename(&'a Username),
    /// Another address, claimed by a locking read (another live account's is
    /// `AdminOutcome::EmailTaken`): assumed (an administrator can waive the proof, not supply
    /// it; an account awaiting activation keeps that standing), nothing pending, every
    /// session ended, the reset and email-change links ended, a notice to the former address
    /// (`FlowMail::EmailChanged`).
    Email(&'a NormalizedEmail),
}

/// With [`AdminChange::PasswordChange`]: whether a password change is due.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PasswordChangeDue {
    /// Due: the next sessions are restricted to the change (`Restriction::MustChangePassword`;
    /// `PasswordChangeProof` takes them, nothing else does), and a launcher gets no bearer
    /// session. Already due: written again, the sessions end all the same. A due access review
    /// ends (47, #1013).
    Required,
    /// Not due any more (47, #720: the administrator's call, unconditionally): the password
    /// stays as it is, so after [`AdminChange::TemporaryPassword`] the temporary password signs
    /// in without the password-change restriction. A due access review still restricts the next
    /// sessions to it (`Restriction::ReviewAccess`), unless the same batch's temporary password
    /// ended it: that result is intended (47); a product that doesn't want it refuses the waiver
    /// in `AccountHooks::may_administer_in` when the target's `access_review_due()`. No change
    /// due: nothing to do.
    Waived,
}

/// With [`AdminChange::TemporaryPassword`]: whether the account keeps the other ways in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OtherWaysIn {
    /// Passkeys, app passwords, linked logins stay.
    Keep,
    /// Removed, as on the reset of an account whose address is neither proven nor assumed
    /// (`AccountHooks::remove_credentials_in`); second factors stay.
    Remove,
}

impl AdminChange<'_> {
    /// The change's action.
    #[must_use]
    pub const fn action(&self) -> AdminAction {
        match self {
            Self::PasswordChange(PasswordChangeDue::Required) => AdminAction::RequirePasswordChange,
            Self::PasswordChange(PasswordChangeDue::Waived) => AdminAction::WaivePasswordChange,
            Self::TemporaryPassword(..) => AdminAction::TemporaryPassword,
            Self::Status(AccountStatus::Active) => AdminAction::Enable,
            Self::Status(AccountStatus::Disabled) => AdminAction::Disable,
            Self::EndSessions => AdminAction::EndSessions,
            Self::Activate => AdminAction::Activate,
            Self::Prove => AdminAction::Prove,
            Self::Unprove => AdminAction::Unprove,
            Self::RemoveSecondFactor => AdminAction::RemoveSecondFactor,
            Self::Rename(_) => AdminAction::Rename,
            Self::Email(_) => AdminAction::Email,
        }
    }
}

/// With `AccountFlows::delete_account_in`: what happens to the deleted account's name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NameAfterDeletion {
    /// Kept by the deleted account: nobody registers it again, so history keeps naming one
    /// account. Released later with `AccountFlows::release_deleted_name_in`.
    Reserve,
    /// Free from the commit on: the deleted account is named `~<id>`, which no username policy
    /// parses.
    Release,
}
