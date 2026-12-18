//! What an account is: [`Account`], its status and standing, and what creates one.

use aster_forge_validation::email::NormalizedEmail;
use aster_forge_validation::identity::username::Username;
use chrono::{DateTime, Utc};

use super::lifecycle::Password;
use super::list::StandingKind;
use crate::credentials::{CredentialAccount, NewPasswordHash, PasswordHash};
use crate::{AccountId, AccountPublicId, SessionVersion};

/// Whether an administrator lets the account be used.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AccountStatus {
    /// In use.
    Active,
    /// Switched off: no sign-in and no session.
    Disabled,
}

impl AccountStatus {
    /// The stored and logged name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Disabled => "disabled",
        }
    }
}

/// Who stands behind the account's email address. Products read it; only the store writes it, and
/// no method takes one (`flows::NewStanding` is what a registration may choose).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmailStanding {
    /// Registered and not activated yet: cannot sign in.
    AwaitingActivation,
    /// May sign in; nobody ever vouched for the address.
    Unchecked,
    /// May sign in; the instance's rules accepted the address without a mail to it.
    Assumed,
    /// May sign in; the owner proved the address.
    Proven {
        /// When.
        at: DateTime<Utc>,
    },
}

impl EmailStanding {
    /// Whether the owner proved the address.
    #[must_use]
    pub const fn is_proven(self) -> bool {
        matches!(self, Self::Proven { .. })
    }

    /// Whether an account with this standing may sign in (its [`AccountStatus`] decides too).
    #[must_use]
    pub const fn may_sign_in(self) -> bool {
        self.kind().may_sign_in()
    }

    /// The standing without the time of the proof.
    #[must_use]
    pub const fn kind(self) -> StandingKind {
        match self {
            Self::AwaitingActivation => StandingKind::AwaitingActivation,
            Self::Unchecked => StandingKind::Unchecked,
            Self::Assumed => StandingKind::Assumed,
            Self::Proven { .. } => StandingKind::Proven,
        }
    }

    /// The stored and logged name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        self.kind().as_str()
    }
}

/// The standing [`AccountStore`](super::AccountStore) inserts a row with: assumed, or awaiting
/// activation for a registration window, which only the account flows' policy gives.
#[derive(Clone, Copy)]
pub(crate) enum RowStanding {
    /// A registration awaiting activation: its window ends this long after the name's claim.
    AwaitingActivation(crate::shared::setting::RegistrationWindow),
    /// Assumed.
    Assumed,
}

impl From<RowStanding> for EmailStanding {
    fn from(standing: RowStanding) -> Self {
        match standing {
            RowStanding::AwaitingActivation(_) => Self::AwaitingActivation,
            RowStanding::Assumed => Self::Assumed,
        }
    }
}

/// A new account an administrator or the server's command line creates, assumed
/// (`AccountFlows::create_account_in`, feature `accounts`). A registration goes through
/// `AccountFlows::register_in`, which also chooses whether it awaits activation. The store
/// generates its id and public id. `Debug` hides the address and the hash.
#[derive(Clone, Copy, Debug)]
pub struct NewAccount<'a> {
    /// The username, unique among all accounts that ever existed.
    pub username: &'a Username,
    /// The address, unique among live accounts.
    pub email: &'a NormalizedEmail,
    /// The password, checked and hashed by `CredentialVerifier::hash_new_password` (feature
    /// `flows`).
    pub password: &'a NewPasswordHash,
    /// Whether the user has to choose a new password first (an administrator set this one).
    pub must_change_password: bool,
    /// The status the account is created with. A disabled account starts disabled and cannot
    /// sign in; no second administrative update is needed.
    pub status: AccountStatus,
}

/// The row `AccountStore` inserts: an administrator's [`NewAccount`], a registration (the account
/// flows), or an account a provider vouched for, which has no password (the external sign-in).
#[derive(Clone, Copy)]
pub(crate) struct NewRow<'a> {
    pub(crate) username: &'a Username,
    pub(crate) email: &'a NormalizedEmail,
    pub(crate) password: Option<&'a PasswordHash>,
    pub(crate) standing: RowStanding,
    pub(crate) must_change_password: bool,
    pub(crate) status: AccountStatus,
}

impl<'a> From<NewAccount<'a>> for NewRow<'a> {
    fn from(new: NewAccount<'a>) -> Self {
        Self {
            username: new.username,
            email: new.email,
            password: Some(new.password.hash()),
            standing: RowStanding::Assumed,
            must_change_password: new.must_change_password,
            status: new.status,
        }
    }
}

/// A live account as one read returned it. Only [`AccountStore`](super::AccountStore) makes one.
/// `Debug` hides the username and the address.
///
/// ```compile_fail,E0451
/// # use aster_forge_auth::accounts::Account;
/// fn raise(account: Account, session_version: aster_forge_auth::SessionVersion) -> Account {
///     Account { session_version, ..account }
/// }
/// ```
#[derive(Clone, PartialEq, Eq)]
pub struct Account {
    pub(super) id: AccountId,
    pub(super) public_id: AccountPublicId,
    pub(super) username: String,
    pub(super) email: String,
    pub(super) standing: EmailStanding,
    pub(super) status: AccountStatus,
    pub(crate) password: Password,
    pub(crate) session_version: SessionVersion,
    pub(super) created_at: DateTime<Utc>,
    pub(super) registration_expires_at: Option<DateTime<Utc>>,
    pub(super) access_review_due: bool,
    pub(super) pending_email: bool,
}

impl Account {
    /// The internal id; never sent to a client.
    #[must_use]
    pub const fn id(&self) -> AccountId {
        self.id
    }

    /// The public id, the JWT subject.
    #[must_use]
    pub const fn public_id(&self) -> AccountPublicId {
        self.public_id
    }

    /// The username, as [`Username`] holds it.
    #[must_use]
    pub fn username(&self) -> &str {
        &self.username
    }

    /// The address, as [`NormalizedEmail`] holds it.
    #[must_use]
    pub fn email(&self) -> &str {
        &self.email
    }

    /// Who stands behind the address.
    #[must_use]
    pub const fn standing(&self) -> EmailStanding {
        self.standing
    }

    /// Whether the account is switched on.
    #[must_use]
    pub const fn status(&self) -> AccountStatus {
        self.status
    }

    /// Whether the account may sign in and keep sessions: active, and not awaiting activation or a
    /// claim.
    #[must_use]
    pub fn may_sign_in(&self) -> bool {
        self.status == AccountStatus::Active && self.standing.may_sign_in()
    }

    /// Whether a local password is set.
    #[must_use]
    pub const fn has_password(&self) -> bool {
        self.password.is_set()
    }

    /// Whether the user has to choose a new password first: issue a session restricted to
    /// `Restriction::MustChangePassword`.
    #[must_use]
    pub const fn must_change_password(&self) -> bool {
        self.password.must_change()
    }

    /// The generation every session of the account carries.
    #[must_use]
    pub const fn session_version(&self) -> SessionVersion {
        self.session_version
    }

    /// When the account was created.
    #[must_use]
    pub const fn created_at(&self) -> DateTime<Utc> {
        self.created_at
    }

    /// The end of a registration's window, set by `AccountStore::create_row` for an account created
    /// awaiting activation: from then on, if it is still awaiting activation, the account may be
    /// removed. Nothing removes it at that moment: the next run of the product's periodic
    /// `AccountFlows::delete_unactivated` after it does, unless the product's hook keeps it.
    /// `None` for every other account, imported ones included, which are never removed this way.
    #[must_use]
    pub const fn registration_expires_at(&self) -> Option<DateTime<Utc>> {
        self.registration_expires_at
    }

    /// Whether the account's access review is due: a password reset made it due, and its new
    /// sessions are restricted to `Restriction::ReviewAccess` (after a due password change)
    /// until the owner finishes the review in such a session
    /// (`AccountFlows::finish_access_review`).
    #[must_use]
    pub const fn access_review_due(&self) -> bool {
        self.access_review_due
    }

    /// Whether an email change awaits confirmation (the address itself is read only by the email
    /// change, under the lock).
    #[must_use]
    pub const fn has_pending_email(&self) -> bool {
        self.pending_email
    }
}

impl std::fmt::Debug for Account {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Account")
            .field("id", &self.id)
            .field("standing", &self.standing)
            .field("status", &self.status)
            .field("session_version", &self.session_version)
            .finish_non_exhaustive()
    }
}

/// An account with its stored password hash, for
/// [`CredentialVerifier::verify`](crate::credentials::CredentialVerifier::verify): what
/// [`AccountStore::find_login_in`](super::AccountStore::find_login_in) returns. `Debug` hides the
/// login value and the hash.
pub struct LoginAccount {
    pub(super) account: Account,
    pub(super) login_key: String,
    pub(super) password_hash: Option<String>,
}

impl LoginAccount {
    /// The account.
    #[must_use]
    pub const fn account(&self) -> &Account {
        &self.account
    }
}

impl CredentialAccount for LoginAccount {
    fn login_key(&self) -> &str {
        &self.login_key
    }

    fn password_hash(&self) -> Option<&str> {
        self.password_hash.as_deref()
    }
}

impl std::fmt::Debug for LoginAccount {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LoginAccount")
            .field("account", &self.account)
            .finish_non_exhaustive()
    }
}

/// A deleted account, as Forge's lock of a deleted account (the purge's, an administrator's) read
/// it: what is left of it. It has no address, standing, hash or session, and converts to nothing
/// that signs in. `Debug` hides the username.
#[derive(Clone, PartialEq, Eq)]
pub struct DeletedAccount {
    pub(super) id: AccountId,
    pub(super) public_id: AccountPublicId,
    pub(super) username: String,
    pub(super) created_at: DateTime<Utc>,
    pub(super) deleted_at: DateTime<Utc>,
}

impl DeletedAccount {
    /// The internal id, never reused.
    #[must_use]
    pub const fn id(&self) -> AccountId {
        self.id
    }

    /// The public id, never reused.
    #[must_use]
    pub const fn public_id(&self) -> AccountPublicId {
        self.public_id
    }

    /// The username the account keeps, so nobody else can take it, or the released name.
    #[must_use]
    pub fn username(&self) -> &str {
        &self.username
    }

    /// When the account was created.
    #[must_use]
    pub const fn created_at(&self) -> DateTime<Utc> {
        self.created_at
    }

    /// When the account was deleted.
    #[must_use]
    pub const fn deleted_at(&self) -> DateTime<Utc> {
        self.deleted_at
    }
}

impl std::fmt::Debug for DeletedAccount {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DeletedAccount")
            .field("id", &self.id)
            .field("deleted_at", &self.deleted_at)
            .finish_non_exhaustive()
    }
}
