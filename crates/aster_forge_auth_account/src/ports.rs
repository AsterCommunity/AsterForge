//! The product side of the account flows: its accounts and its mail.

use std::fmt::Display;
use std::str::FromStr;

use sea_orm::DatabaseTransaction;

use crate::NormalizedEmail;

/// Where an account stands, as far as the flows are concerned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountStatus {
    /// The account may not act at all (disabled, banned, deleted).
    Inactive,
    /// The account may act; its address is not confirmed yet.
    EmailUnconfirmed,
    /// The account may act and has confirmed its address. Only a confirmed
    /// address decides ownership; a pending change reserves nothing.
    EmailConfirmed,
}

/// What the flows need to know about one account, read under its row lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountSnapshot<Id> {
    /// The account's identifier.
    pub id: Id,
    /// The account's address as stored (`users.email`).
    pub email: NormalizedEmail,
    /// Where the account stands.
    pub status: AccountStatus,
}

/// What an account must be for a step to act on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Requirement {
    /// Active, with its address not yet confirmed (activation).
    Unconfirmed,
    /// Active, with its address confirmed (everything else).
    Confirmed,
}

impl<Id> AccountSnapshot<Id> {
    /// Whether the account meets `requirement` with `email` as its stored
    /// address: the one eligibility rule of every flow.
    pub(crate) fn meets(&self, requirement: Requirement, email: &NormalizedEmail) -> bool {
        self.email == *email && self.is(requirement)
    }

    /// Whether the account meets `requirement`, whatever its address.
    pub(crate) const fn is(&self, requirement: Requirement) -> bool {
        match (requirement, self.status) {
            (Requirement::Unconfirmed, AccountStatus::EmailUnconfirmed)
            | (Requirement::Confirmed, AccountStatus::EmailConfirmed) => true,
            (Requirement::Unconfirmed, AccountStatus::Inactive | AccountStatus::EmailConfirmed)
            | (Requirement::Confirmed, AccountStatus::Inactive | AccountStatus::EmailUnconfirmed) => {
                false
            }
        }
    }

    /// Whether the account may act at all.
    pub(crate) const fn is_active(&self) -> bool {
        match self.status {
            AccountStatus::Inactive => false,
            AccountStatus::EmailUnconfirmed | AccountStatus::EmailConfirmed => true,
        }
    }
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
        to: &'a NormalizedEmail,
        /// The link secret.
        secret: &'a str,
    },
    /// Lets the owner set a new password. Link with `secret`.
    PasswordReset {
        /// Recipient.
        to: &'a NormalizedEmail,
        /// The link secret.
        secret: &'a str,
    },
    /// Tells the owner the password was changed through a reset.
    PasswordChanged {
        /// Recipient.
        to: &'a NormalizedEmail,
    },
    /// Confirms a requested email change; sent to the new address. Link with
    /// `secret`.
    EmailChangeConfirmation {
        /// Recipient: the requested new address.
        to: &'a NormalizedEmail,
        /// The link secret.
        secret: &'a str,
    },
    /// Sent instead of a confirmation when the requested address already
    /// belongs to another account: it receives a notice, never a link.
    EmailAddressInUse {
        /// Recipient: the requested address.
        to: &'a NormalizedEmail,
    },
    /// Tells the previous address that the account's email changed.
    EmailChanged {
        /// Recipient: the previous address.
        to: &'a NormalizedEmail,
        /// The new address.
        new_email: &'a NormalizedEmail,
    },
    /// Proves an address for an external sign-in. Link with `secret`.
    ExternalEmailVerification {
        /// Recipient.
        to: &'a NormalizedEmail,
        /// The link secret.
        secret: &'a str,
        /// The provider being signed in with.
        provider_key: &'a str,
    },
    /// A sign-in code.
    EmailCode {
        /// Recipient.
        to: &'a NormalizedEmail,
        /// The numeric code.
        code: &'a str,
    },
}

impl AccountMail<'_> {
    /// The recipient address.
    #[must_use]
    pub const fn to(&self) -> &NormalizedEmail {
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
    /// confirmed or not) equals `email`.
    async fn lock_account_by_email(
        &self,
        txn: &DatabaseTransaction,
        email: &NormalizedEmail,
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
        email: &NormalizedEmail,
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
        new_email: &NormalizedEmail,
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

/// An account's stored key: its id's `Display` form, refused unless it parses
/// back (`FromStr`) into the same id. A key that would not round-trip is never
/// stored, so no link or identity is written that could not be read back.
fn stored_key<Id: Display + FromStr + PartialEq, E>(
    id: &Id,
) -> Result<String, crate::FlowError<E>> {
    let key = id.to_string();
    if key.parse::<Id>().ok().as_ref() == Some(id) {
        Ok(key)
    } else {
        Err(crate::FlowError::InvalidAccountId)
    }
}

/// An account's verification subject: its id's stored key.
pub(crate) fn subject_of<Id: Display + FromStr + PartialEq, E>(
    id: &Id,
) -> Result<aster_forge_db::verification::VerificationSubject, crate::FlowError<E>> {
    aster_forge_db::verification::VerificationSubject::new(stored_key(id)?)
        .map_err(|_| crate::FlowError::InvalidAccountId)
}

/// An account's key in the external-auth tables: its id's stored key.
pub(crate) fn account_key_of<Id: Display + FromStr + PartialEq, E>(
    id: &Id,
) -> Result<aster_forge_db::external_auth::AccountKey, crate::FlowError<E>> {
    Ok(aster_forge_db::external_auth::AccountKey::new(stored_key(
        id,
    )?)?)
}

/// The account id a stored key names.
pub(crate) fn account_id_of<Id: FromStr, E>(stored: &str) -> Result<Id, crate::FlowError<E>> {
    stored
        .parse()
        .map_err(|_| crate::FlowError::InvalidAccountId)
}
