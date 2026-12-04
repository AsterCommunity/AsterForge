//! [`AccountPort`]: the product's account table as Forge's account flows use it (feature
//! `account-flows`).
//!
//! The account table stays in the product for now. The flows (activation, password reset,
//! email change, external sign-in) reach it only through this port, whose methods are the
//! intents of the planned Forge account store: lock, create, find, change the password, set the
//! status, verify or change the email, bump the session version, delete. When Forge owns the
//! table it provides exactly these signatures and the product deletes its implementation; call
//! sites keep their arguments.
//!
//! Products check their implementation with the conformance suite
//! (`test_support::account_port`, feature `test-support`) on every backend they support.

use std::future::Future;

use aster_forge_validation::email::NormalizedEmail;
use aster_forge_validation::login::LoginIdentifier;
use aster_forge_validation::username::Username;
use chrono::{DateTime, Utc};
use sea_orm::ConnectionTrait;

use super::witness::AuthTxn;
use super::witness::stage::{self, NoAccount, Open};
use super::{AccountId, AccountPublicId, LoginAccount, SessionVersion};
use crate::{Clock, PasswordHash};

/// Whether an account may sign in. "Waiting for activation" is not a status: it is
/// [`Account::email_verified_at`] being `None`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum AccountStatus {
    /// The account may sign in.
    Active,
    /// An administrator disabled the account.
    Disabled,
}

/// One account row, as the port read it. Every value is canonical: a stored value that isn't
/// (a username the product's policy doesn't produce, an unnormalized email, a public id that
/// isn't a lowercase UUID v4, a negative session version) is the port's error, never an
/// `Account`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Account {
    /// The internal id, server-side only.
    pub id: AccountId,
    /// The public id, the only identity a client sees.
    pub public_id: AccountPublicId,
    /// The username, as the product's `UsernamePolicy` produced it.
    pub username: Username,
    /// The confirmed address: the only email ownership fact. A pending change reserves nothing.
    pub email: NormalizedEmail,
    /// When [`Self::email`] was verified; `None` while the account waits for activation.
    pub email_verified_at: Option<DateTime<Utc>>,
    /// The address a change waits on, for display only. The verification token's target is the
    /// authoritative new address.
    pub pending_email: Option<NormalizedEmail>,
    /// Whether the account may sign in.
    pub status: AccountStatus,
    /// The next sign-in must set a new password.
    pub must_change_password: bool,
    /// The account-wide session generation.
    pub session_version: SessionVersion,
    /// The account has a local password.
    pub has_password: bool,
    /// When the account was created.
    pub created_at: DateTime<Utc>,
    /// When a column of this type last changed.
    pub updated_at: DateTime<Utc>,
}

/// How to find one account: one key type, so there is one find and one lock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccountKey<'a> {
    /// By internal id.
    Id(AccountId),
    /// By public id.
    PublicId(AccountPublicId),
    /// By username.
    Username(&'a Username),
    /// By the confirmed address ([`Account::email`]); never by a pending one.
    Email(&'a NormalizedEmail),
}

impl<'a> From<&'a LoginIdentifier> for AccountKey<'a> {
    fn from(identifier: &'a LoginIdentifier) -> Self {
        match identifier {
            LoginIdentifier::Username(username) => Self::Username(username),
            LoginIdentifier::Email(email) => Self::Email(email),
        }
    }
}

/// What [`AccountPort::lock`] found.
#[derive(Debug)]
#[must_use = "the witness moves on with the result"]
pub enum Locked<'t> {
    /// The row is locked; the witness holds the account.
    Locked {
        /// The witness at [`stage::Account`], holding [`Account::id`].
        auth: AuthTxn<'t, stage::Account>,
        /// The row, read under the lock.
        account: Account,
    },
    /// No account has the key. The witness comes back unchanged, so an anonymous flow goes on at
    /// [`stage::Open`].
    NotFound(AuthTxn<'t, Open, NoAccount>),
}

/// What [`AccountPort::create`] did.
#[derive(Debug)]
#[must_use = "the witness moves on with the result"]
pub enum Created<'t> {
    /// The account was inserted; the insert holds its row's lock.
    Created {
        /// The witness at [`stage::Account`], holding the new [`Account::id`].
        auth: AuthTxn<'t, stage::Account>,
        /// The new row.
        account: Account,
    },
    /// Another account has the username. Nothing was written; the witness comes back at
    /// [`stage::Open`] and the transaction stays usable.
    UsernameTaken(AuthTxn<'t, Open, NoAccount>),
    /// Another account has the address (checked after the username). Nothing was written; the
    /// witness comes back at [`stage::Open`] and the transaction stays usable.
    EmailTaken(AuthTxn<'t, Open, NoAccount>),
}

/// A new account for [`AccountPort::create`].
#[derive(Clone, Copy, Debug)]
pub struct NewAccount<'a> {
    /// The username.
    pub username: &'a Username,
    /// The address.
    pub email: &'a NormalizedEmail,
    /// The address is verified at creation (`email_verified_at` = now); `false` leaves the
    /// account waiting for activation.
    pub email_verified: bool,
    /// The local password, or `None` for an account without one (external sign-up).
    pub password: Option<&'a PasswordHash>,
    /// The first sign-in must set a new password.
    pub must_change_password: bool,
    /// The initial status.
    pub status: AccountStatus,
}

/// Why [`AccountPort::set_password`] sets a password.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PasswordChange {
    /// The account holder chose it (a change or a reset): clears
    /// [`Account::must_change_password`] and bumps the session version.
    Chosen,
    /// An administrator set it: sets [`Account::must_change_password`] and bumps the session
    /// version.
    Temporary,
    /// The same password under new hash parameters: changes only the hash.
    Rehash,
}

/// Whether an address is verified.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EmailVerification {
    /// Verified now.
    Verified,
    /// Not verified.
    Unverified,
}

/// What [`AccountPort::set_email`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[must_use]
pub enum EmailChange {
    /// The account now has the address.
    Changed,
    /// The account already had the address; nothing was written.
    Unchanged,
    /// Another account has the address; nothing was written and the transaction stays usable.
    Taken,
}

/// The product's account table, as Forge's account flows use it. Shaped exactly like the
/// planned Forge account store: when Forge owns the table it provides these methods and the
/// product deletes its implementation.
///
/// # Contract
///
/// Products check it with the conformance suite (`test_support::account_port`).
///
/// - **Locks.** [`Self::lock`] locks the row (`SELECT … FOR UPDATE` through
///   `aster_forge_db::lock::LockingSelect`; on `SQLite` the writer transaction serializes) and
///   only then moves the witness with [`AuthTxn::account_locked`]. Forge can't check that the
///   locked row is the one named there, so only the port should call it (a documented rule,
///   which the conformance suite checks for the port; it becomes crate-private when Forge owns
///   the table).
/// - **Writes** take the witness of the locked account and write only that row, computed from
///   the row as it is under the lock (a locking read: on `MySQL` a plain read may return the
///   transaction's snapshot from before the lock). Each reads `clock` at most once, and the row
///   lock is already held, so the reading follows the lock. A write that changes nothing writes
///   nothing (`updated_at` stays).
/// - **Transactions.** The port never begins, commits or rolls back:
///   [`with_auth_transaction`](crate::with_auth_transaction) does, after its callback returns.
///   A write reported as done commits only with the callback's `Ok`; a port error should make
///   the callback return `Err`, which rolls everything back. A future dropped mid-call leaves
///   the transaction to the same boundary, which never commits a callback that did not return.
/// - **Authorization.** Holding an account's lock says nothing about who may act on it: the
///   product (or the flow kernel) decides that before it writes.
/// - **Session versions** (one rule, so no caller can forget it): the version is bumped in the
///   same write, and the new value returned, by [`Self::set_password`] with
///   [`PasswordChange::Chosen`] or [`PasswordChange::Temporary`], [`Self::set_status`] when the
///   status changes, [`Self::set_email_verification`] when it unverifies a verified address, and
///   [`Self::bump_session_version`]. Nothing else bumps it. A bump past `i64::MAX` (the stored
///   range) is the port's error, never a wrap.
/// - **Keys are byte-exact.** Usernames, addresses and public ids compare bytes on every backend
///   (on `MySQL` a binary collation, `aster_forge_db_migration::ddl::binary_key`), so two
///   canonical values never match each other: `jose@…` and `josé@…` are two accounts.
/// - **Fail closed.** A stored value that isn't canonical is the port's error, never an
///   [`Account`] ([`Account`] lists the checks).
/// - **Email.** [`Account::email`] alone is unique; [`Account::pending_email`] reserves nothing
///   and no lookup matches it.
pub trait AccountPort: Send + Sync + 'static {
    /// The product's error. Forge carries it unchanged.
    type Error: std::error::Error + Send + Sync + 'static;

    /// Locks the account `key` names, reads it under the lock, and moves the witness to
    /// [`stage::Account`] holding it. [`AccountKey::Email`] matches the confirmed address only.
    /// When no account has the key the witness comes back at [`stage::Open`].
    ///
    /// # Errors
    ///
    /// A database failure (a lock wait timeout or deadlock included), or a stored value that
    /// isn't canonical.
    fn lock<'t>(
        &self,
        auth: AuthTxn<'t, Open, NoAccount>,
        key: AccountKey<'_>,
    ) -> impl Future<Output = Result<Locked<'t>, Self::Error>> + Send;

    /// Inserts an account with a new [`AccountPublicId::generate`] id, session version 1 and
    /// `created_at` = `updated_at` = one reading of `clock`. The insert holds the new row's lock,
    /// so the witness moves to [`stage::Account`] as with [`Self::lock`].
    ///
    /// A taken username or address writes nothing and leaves the transaction usable (on
    /// `PostgreSQL` a failed statement would abort it: insert with `ON CONFLICT DO NOTHING`, on
    /// `MySQL` `ON DUPLICATE KEY UPDATE id = id`, then read the holder back with a locking read).
    /// The username is checked first.
    ///
    /// # Errors
    ///
    /// A database failure, or a clock reading outside the stored range.
    fn create<'t>(
        &self,
        auth: AuthTxn<'t, Open, NoAccount>,
        new: NewAccount<'_>,
        clock: &dyn Clock,
    ) -> impl Future<Output = Result<Created<'t>, Self::Error>> + Send;

    /// The account `key` names, read on `conn` without a lock: the product's writer, or a read
    /// snapshot it shares with its own query.
    ///
    /// # Errors
    ///
    /// A database failure, or a stored value that isn't canonical.
    fn find_in<C: ConnectionTrait>(
        &self,
        conn: &C,
        key: AccountKey<'_>,
    ) -> impl Future<Output = Result<Option<Account>, Self::Error>> + Send;

    /// The account `identifier` names, with its stored password hash, for
    /// [`CredentialVerifier`](crate::CredentialVerifier). Read on `conn` without a lock.
    ///
    /// # Errors
    ///
    /// A database failure, or a stored value that isn't canonical.
    fn find_login_in<C: ConnectionTrait>(
        &self,
        conn: &C,
        identifier: &LoginIdentifier,
    ) -> impl Future<Output = Result<Option<LoginAccount>, Self::Error>> + Send;

    /// Sets the locked account's password hash, for `change`'s reason; returns the session
    /// version after the write.
    ///
    /// # Errors
    ///
    /// A database failure, an exhausted session version, or a clock reading outside the stored
    /// range.
    fn set_password(
        &self,
        auth: &AuthTxn<'_, stage::Account>,
        hash: &PasswordHash,
        change: PasswordChange,
        clock: &dyn Clock,
    ) -> impl Future<Output = Result<SessionVersion, Self::Error>> + Send;

    /// Sets the locked account's confirmed address with `verification`, and clears its pending
    /// address. [`EmailChange::Taken`] when another account has `email` (nothing written, the
    /// transaction usable). A concurrent claim this transaction can't see yet makes the unique
    /// index refuse the write: that is the port's error, never [`EmailChange::Changed`].
    ///
    /// # Errors
    ///
    /// A database failure (the unique index refusing a concurrent claim included), or a clock
    /// reading outside the stored range.
    fn set_email(
        &self,
        auth: &AuthTxn<'_, stage::Account>,
        email: &NormalizedEmail,
        verification: EmailVerification,
        clock: &dyn Clock,
    ) -> impl Future<Output = Result<EmailChange, Self::Error>> + Send;

    /// Marks the locked account's address verified (now, unless it already is) or unverified;
    /// returns the session version after the write.
    ///
    /// # Errors
    ///
    /// A database failure, an exhausted session version, or a clock reading outside the stored
    /// range.
    fn set_email_verification(
        &self,
        auth: &AuthTxn<'_, stage::Account>,
        verification: EmailVerification,
        clock: &dyn Clock,
    ) -> impl Future<Output = Result<SessionVersion, Self::Error>> + Send;

    /// Sets or clears the locked account's pending address (display only).
    ///
    /// # Errors
    ///
    /// A database failure, or a clock reading outside the stored range.
    fn set_pending_email(
        &self,
        auth: &AuthTxn<'_, stage::Account>,
        pending: Option<&NormalizedEmail>,
        clock: &dyn Clock,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Sets the locked account's status; returns the session version after the write.
    ///
    /// # Errors
    ///
    /// A database failure, an exhausted session version, or a clock reading outside the stored
    /// range.
    fn set_status(
        &self,
        auth: &AuthTxn<'_, stage::Account>,
        status: AccountStatus,
        clock: &dyn Clock,
    ) -> impl Future<Output = Result<SessionVersion, Self::Error>> + Send;

    /// Bumps the locked account's session version, ending its sessions; returns the new one.
    ///
    /// # Errors
    ///
    /// A database failure, an exhausted session version, or a clock reading outside the stored
    /// range.
    fn bump_session_version(
        &self,
        auth: &AuthTxn<'_, stage::Account>,
        clock: &dyn Clock,
    ) -> impl Future<Output = Result<SessionVersion, Self::Error>> + Send;

    /// Deletes the locked account. It consumes the witness, so nothing follows it in the
    /// transaction: delete the product's dependent rows first.
    ///
    /// # Errors
    ///
    /// A database failure.
    fn delete(
        &self,
        auth: AuthTxn<'_, stage::Account>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;
}
