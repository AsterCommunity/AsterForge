//! The product side of the account flows: its accounts and its mail.

use std::fmt::Display;
use std::str::FromStr;

use sea_orm::DatabaseTransaction;

/// What the flows need to know about one account, read under its row lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountSnapshot<Id> {
    /// The account's identifier.
    pub id: Id,
    /// The account's email address as stored (`users.email`), already
    /// normalized with `aster_forge_validation::email::normalize_email`.
    pub email: String,
    /// Whether that address is confirmed. Only a confirmed address decides
    /// ownership; a pending change reserves nothing.
    pub email_verified: bool,
    /// Whether the account may act at all (not disabled, banned or deleted).
    pub active: bool,
}

/// The outcome of [`AccountPorts::change_email`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmailChangeApplied {
    /// The account's confirmed address is now the new one.
    Changed,
    /// Another account holds the address (the product's unique constraint on
    /// `users.email` said so); nothing changed.
    AddressTaken,
}

/// A message the flows ask the product to send. The product renders its own
/// templates and enqueues them in the same transaction (its mail outbox), so
/// a rolled-back flow sends nothing. Secrets appear only here, and `Debug`
/// hides them.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum AccountMail<'a> {
    /// Confirms a new account's address. Link with `secret`.
    Activation {
        /// Recipient.
        to: &'a str,
        /// The link secret.
        secret: &'a str,
    },
    /// Lets the owner set a new password. Link with `secret`.
    PasswordReset {
        /// Recipient.
        to: &'a str,
        /// The link secret.
        secret: &'a str,
    },
    /// Tells the owner the password was changed through a reset.
    PasswordChanged {
        /// Recipient.
        to: &'a str,
    },
    /// Confirms a requested email change; sent to the new address. Link with
    /// `secret`.
    EmailChangeConfirmation {
        /// Recipient: the requested new address.
        to: &'a str,
        /// The link secret.
        secret: &'a str,
    },
    /// Sent instead of a confirmation when the requested address already
    /// belongs to another account: it receives a notice, never a link.
    EmailAddressInUse {
        /// Recipient: the requested address.
        to: &'a str,
    },
    /// Tells the previous address that the account's email changed.
    EmailChanged {
        /// Recipient: the previous address.
        to: &'a str,
        /// The new address.
        new_email: &'a str,
    },
    /// Proves an address for an external sign-in. Link with `secret`.
    ExternalEmailVerification {
        /// Recipient.
        to: &'a str,
        /// The link secret.
        secret: &'a str,
        /// The provider being signed in with.
        provider_key: &'a str,
    },
    /// A sign-in code.
    EmailCode {
        /// Recipient.
        to: &'a str,
        /// The numeric code.
        code: &'a str,
    },
}

impl AccountMail<'_> {
    /// The recipient address.
    #[must_use]
    pub const fn to(&self) -> &str {
        match self {
            Self::Activation { to, .. }
            | Self::PasswordReset { to, .. }
            | Self::PasswordChanged { to }
            | Self::EmailChangeConfirmation { to, .. }
            | Self::EmailAddressInUse { to }
            | Self::EmailChanged { to, .. }
            | Self::ExternalEmailVerification { to, .. }
            | Self::EmailCode { to, .. } => to,
        }
    }

    /// A stable label for logs and metrics.
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Activation { .. } => "activation",
            Self::PasswordReset { .. } => "password_reset",
            Self::PasswordChanged { .. } => "password_changed",
            Self::EmailChangeConfirmation { .. } => "email_change_confirmation",
            Self::EmailAddressInUse { .. } => "email_address_in_use",
            Self::EmailChanged { .. } => "email_changed",
            Self::ExternalEmailVerification { .. } => "external_email_verification",
            Self::EmailCode { .. } => "email_code",
        }
    }
}

impl std::fmt::Debug for AccountMail<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AccountMail")
            .field("kind", &self.kind())
            .finish_non_exhaustive()
    }
}

/// The product's accounts and mail, as the flows use them.
///
/// Every method runs inside the transaction the flow opened, on the writer.
/// Lock reads must take the account row lock
/// (`aster_forge_db::lock::LockingSelect`), so cooldowns, eligibility and the
/// change decided on the row cannot race another request. Errors are returned
/// unchanged inside [`crate::FlowError::Ports`] and roll the flow back.
#[async_trait::async_trait]
pub trait AccountPorts: Send + Sync + 'static {
    /// The account identifier. Its `Display` form is the stored key (the
    /// verification subject, the external identity's account) and must be
    /// 1 to 191 bytes, without surrounding whitespace or control characters,
    /// one canonical spelling per account, and parse back with `FromStr`.
    /// Ids outside that are refused as `FlowError::InvalidAccountId`.
    type AccountId: Clone + Display + FromStr + PartialEq + Send + Sync + 'static;
    /// The product's error.
    type Error: std::error::Error + Send + Sync + 'static;

    /// Locks and returns the account whose stored address (`users.email`,
    /// confirmed or not) equals `email`, which is already normalized.
    async fn lock_account_by_email(
        &self,
        txn: &DatabaseTransaction,
        email: &str,
    ) -> Result<Option<AccountSnapshot<Self::AccountId>>, Self::Error>;

    /// Locks and returns the account `id`.
    async fn lock_account(
        &self,
        txn: &DatabaseTransaction,
        id: &Self::AccountId,
    ) -> Result<Option<AccountSnapshot<Self::AccountId>>, Self::Error>;

    /// The account whose **confirmed** address is `email`, if any. Pending
    /// changes and unconfirmed registrations do not own an address.
    async fn confirmed_owner(
        &self,
        txn: &DatabaseTransaction,
        email: &str,
    ) -> Result<Option<Self::AccountId>, Self::Error>;

    /// Marks the account's current address confirmed.
    async fn mark_email_verified(
        &self,
        txn: &DatabaseTransaction,
        id: &Self::AccountId,
    ) -> Result<(), Self::Error>;

    /// Makes `new_email` the account's confirmed address, or reports that
    /// another account holds it (the product's unique constraint decides).
    async fn change_email(
        &self,
        txn: &DatabaseTransaction,
        id: &Self::AccountId,
        new_email: &str,
    ) -> Result<EmailChangeApplied, Self::Error>;

    /// Replaces the password hash and revokes the account's sessions.
    async fn set_password_hash(
        &self,
        txn: &DatabaseTransaction,
        id: &Self::AccountId,
        password_hash: &str,
    ) -> Result<(), Self::Error>;

    /// Enqueues `mail` in the transaction.
    async fn enqueue_mail(
        &self,
        txn: &DatabaseTransaction,
        mail: AccountMail<'_>,
    ) -> Result<(), Self::Error>;
}
