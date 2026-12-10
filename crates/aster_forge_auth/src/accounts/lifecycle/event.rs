//! What happens to an account: [`Event`], with the facts a decision needs ([`Need`]).

use aster_forge_validation::email::NormalizedEmail;
use aster_forge_validation::identity::username::Username;

use super::audit::AdminAction;
use crate::accounts::AccountStatus;
use crate::credentials::NewPasswordHash;

/// A change of an account, or an attempt at one. The facts a decision needs that the account's
/// row doesn't hold (the product's answer, whether a name is free) are fields, unknown until the
/// flow learns them: [`super::next`] asks for each ([`Decision::Need`](super::Decision::Need)),
/// in the order the flow must learn them, and only when the decision depends on it.
#[derive(Clone, Debug)]
pub enum Event<'a> {
    /// A batch of administrative changes (`AccountFlows::administer_in`).
    Administer(AdminBatch<'a>),
    /// An administrator deletes the account (`AccountFlows::delete_account_in`).
    Delete {
        /// What happens to its name.
        name: NameAfterDeletion,
        /// The product's `may_delete_in`.
        allowed: Option<bool>,
    },
    /// An administrator releases a deleted account's name
    /// (`AccountFlows::release_deleted_name_in`).
    ReleaseName {
        /// The product's `may_release_name_in`.
        allowed: Option<bool>,
    },
    /// The upkeep removes an expired registration hold
    /// (`AccountFlows::delete_unactivated`): the state is the account the hold's
    /// name named, locked, or [`super::State::Absent`].
    RemoveUnactivated {
        /// Whether the read before the lock found a live account with the name (absent at the
        /// lock, it was deleted meanwhile).
        named: bool,
        /// Whether the account the lock found has another name now.
        renamed: bool,
        /// The product's `remove_unactivated_in`: `false` keeps the account.
        remove: Option<bool>,
    },
    /// The product finished the account's access review
    /// ([`crate::accounts::AccountStore::finish_access_review_in`]).
    FinishAccessReview,
}

/// What a decision waits for: learn it, set it on the event, and decide again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Need {
    /// The product's `may_administer_in` for the batch's change at this index.
    MayAdminister(usize),
    /// Claim the name of the batch's rename at this index (a registration's claim: it locks the
    /// name's hold row) and tell whether it is taken.
    ClaimName(usize),
    /// Whether the batch's email change at this index names the account's own address, else
    /// whether another live account has it, by a locking read.
    CheckAddress(usize),
    /// Remove the account's second factors and tell whether there were any. Asked only once
    /// nothing can refuse the batch any more.
    RemoveSecondFactors,
    /// The product's `may_delete_in`.
    MayDelete,
    /// The product's `may_release_name_in`.
    MayReleaseName,
    /// The product's `remove_unactivated_in`.
    RemoveUnactivated,
}

/// A batch of administrative changes and what the flow learned about each.
#[derive(Clone, Debug)]
pub struct AdminBatch<'a> {
    pub(super) changes: &'a [AdminChange<'a>],
    pub(super) allowed: Vec<Option<bool>>,
    pub(super) claims: Vec<Option<NameClaim>>,
    pub(super) addresses: Vec<Option<AddressCheck>>,
    pub(super) second_factors_removed: Option<bool>,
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

impl<'a> AdminBatch<'a> {
    /// `changes`, nothing learned yet.
    #[must_use]
    pub fn new(changes: &'a [AdminChange<'a>]) -> Self {
        Self {
            changes,
            allowed: vec![None; changes.len()],
            claims: vec![None; changes.len()],
            addresses: vec![None; changes.len()],
            second_factors_removed: None,
        }
    }

    /// The changes.
    #[must_use]
    pub const fn changes(&self) -> &'a [AdminChange<'a>] {
        self.changes
    }

    /// The product's answer for the change at `index`.
    pub fn set_allowed(&mut self, index: usize, allowed: bool) {
        self.allowed[index] = Some(allowed);
    }

    /// The claim of the rename at `index`.
    pub fn set_claim(&mut self, index: usize, claim: NameClaim) {
        self.claims[index] = Some(claim);
    }

    /// What the check of the address of the email change at `index` found.
    pub fn set_address(&mut self, index: usize, check: AddressCheck) {
        self.addresses[index] = Some(check);
    }

    /// Whether removing the second factors removed any.
    pub const fn set_second_factors_removed(&mut self, removed: bool) {
        self.second_factors_removed = Some(removed);
    }
}

/// An administrative change of an account, for `AccountFlows::administer_in`. Exhaustive: the
/// product's `may_administer_in` matches every change, so a new one is a compile error there, not
/// a change it allows unread.
#[derive(Clone, Copy, Debug)]
pub enum AdminChange<'a> {
    /// A password change is due: the account is signed out everywhere (its session version
    /// moves), its next sessions are restricted to the change (`Restriction::MustChangePassword`;
    /// `PasswordChangeProof` takes them, nothing else does), and a launcher gets no bearer
    /// session.
    RequirePasswordChange,
    /// A temporary password the administrator chose, hashed outside the lock by the product's
    /// verifier (`CredentialVerifier::hash_new_password`,
    /// within the password limit a sign-in checks, so the account can't be locked by an over-long
    /// one): set, a password change due, signed out everywhere, every
    /// outstanding reset link ended, and the "password changed" notice mailed.
    /// [`OtherWaysIn::Remove`] also removes what gives access without a sign-in. The standing
    /// stays: an account awaiting activation still can't sign in, so batch
    /// [`AdminChange::Activate`] with it. A disabled account is refused.
    TemporaryPassword(&'a NewPasswordHash, OtherWaysIn),
    /// Enabled or disabled: the session version moves; disabling ends every outstanding reset
    /// link. Already in that status: nothing to do.
    Status(AccountStatus),
    /// "Sign out everywhere": the session version moves.
    EndSessions,
    /// An account awaiting activation becomes assumed (an administrator waives the proof of the
    /// address) and leaves its registration window. Any other: nothing to do.
    Activate,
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

/// With [`AdminChange::TemporaryPassword`]: whether the account keeps the other ways in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OtherWaysIn {
    /// Passkeys, app passwords, linked logins stay.
    Keep,
    /// Removed, as on the reset of an unproven account
    /// (`AccountHooks::remove_credentials_in`); second factors stay.
    Remove,
}

impl AdminChange<'_> {
    /// The change's action.
    #[must_use]
    pub const fn action(&self) -> AdminAction {
        match self {
            Self::RequirePasswordChange => AdminAction::RequirePasswordChange,
            Self::TemporaryPassword(..) => AdminAction::TemporaryPassword,
            Self::Status(AccountStatus::Active) => AdminAction::Enable,
            Self::Status(AccountStatus::Disabled) => AdminAction::Disable,
            Self::EndSessions => AdminAction::EndSessions,
            Self::Activate => AdminAction::Activate,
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
