//! [`MfaStoreError`]: why an MFA store operation failed, and the field an entry was refused for.

use aster_forge_crypto::CryptoError;
use aster_forge_db::DbError;
use aster_forge_utils::time::TimestampProblem;

use crate::mfa::budget::SecondFactorBudgetError;

/// The value an [`MfaStoreError::InvalidEntry`] refers to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MfaField {
    /// The provisioning URI's issuer label.
    Issuer,
    /// The provisioning URI's account label.
    AccountLabel,
}

impl std::fmt::Display for MfaField {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Issuer => "TOTP issuer label",
            Self::AccountLabel => "TOTP account label",
        })
    }
}

/// Why an [`MfaField`] was refused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MfaFieldProblem {
    /// The value is empty.
    Empty,
    /// The label contains a colon, which the Key URI Format reserves as the label separator.
    ContainsColon,
    /// The value is longer than allowed.
    TooLong {
        /// The maximum length in bytes.
        max_bytes: usize,
    },
}

impl std::fmt::Display for MfaFieldProblem {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => formatter.write_str("must not be empty"),
            Self::ContainsColon => formatter.write_str("must not contain a colon"),
            Self::TooLong { max_bytes } => write!(formatter, "must be at most {max_bytes} bytes"),
        }
    }
}

/// Errors of [`MfaStore`](crate::mfa::MfaStore). `Display` never shows secrets, codes or driver
/// text: the sources carry the details.
#[derive(Debug, thiserror::Error)]
pub enum MfaStoreError {
    /// A request value was refused; nothing was written.
    #[error("{field} {problem}")]
    InvalidEntry {
        /// The refused value.
        field: MfaField,
        /// Why it was refused.
        problem: MfaFieldProblem,
    },
    /// A stored TOTP secret did not open (another key, a damaged envelope, or an envelope moved
    /// to another account or slot) or is not a valid secret.
    #[error("a stored TOTP secret could not be opened")]
    SecretUnreadable(#[source] Option<CryptoError>),
    /// Sealing a new TOTP secret failed.
    #[error("a TOTP secret could not be sealed")]
    Sealing(#[source] CryptoError),
    /// The clock reads a time the store cannot use (a `Clock` reading:
    /// before the epoch, after [`aster_forge_utils::time::LATEST_STORABLE`], or inside a leap
    /// second); or a timestamp derived from it (an enrolment's expiry) would pass that.
    #[error("the clock is outside the range MFA can use")]
    Clock(#[source] TimestampProblem),
    /// The second-factor budget gave no decision; nothing was verified.
    #[error("the second-factor budget gave no decision")]
    Budget(#[source] SecondFactorBudgetError),
    /// A database operation failed. The [`DbError`] (its `source()`) carries Forge's
    /// classification.
    #[error("the MFA database operation failed")]
    Database(#[from] DbError),
    /// Checking an email code failed otherwise than in the database or the clock (which are
    /// [`Self::Database`] and [`Self::Clock`]): a store refused the account's subject or its row.
    #[error("the email code could not be checked")]
    EmailCode(#[source] EmailCodeError),
    /// The product's [`LegacyRecoveryCodes`](crate::mfa::LegacyRecoveryCodes) hook failed
    /// (feature `legacy-recovery-codes`). The source is the product's own error; the transaction
    /// rolls back when it is returned from the callback.
    #[cfg(feature = "legacy-recovery-codes")]
    #[error("the product's legacy recovery codes failed")]
    LegacyRecoveryCodes(#[from] crate::mfa::LegacyRecoveryCodesError),
}

/// Why checking an email code failed, for [`MfaStoreError::EmailCode`].
#[derive(Debug, thiserror::Error)]
pub enum EmailCodeError {
    /// The `EmailCodes` given to the step was computed for another account or another pending
    /// sign-in: a product bug. Nothing was checked; roll back.
    #[error("the email codes answer belongs to another sign-in")]
    AnotherSignIn,
    /// The token store refused the account's subject.
    #[error("the token store refused the email code's subject")]
    Tokens(#[source] crate::verification::VerificationStoreError),
    /// Proving the address failed.
    #[error("the address could not be marked proven")]
    Accounts(#[source] crate::accounts::AccountStoreError),
    /// Writing the proof's audit entry failed otherwise than in the database.
    #[error("the address proof could not be audited")]
    Audit(#[source] aster_forge_audit::AuditLogStoreError),
    /// The proof's audit key was taken already: a product bug, or a retry that reused the
    /// `EmailCodes` of an attempt that wrote it. Roll back.
    #[error("the address proof's audit key is taken")]
    KeyTaken,
    /// The account lifecycle's decision on the proof is not one this step applies: a Forge bug.
    /// Nothing was written that the rollback keeps.
    #[error("the address proof does not match the account lifecycle")]
    LifecycleMismatch,
}

impl From<aster_forge_audit::AuditLogStoreError> for MfaStoreError {
    fn from(error: aster_forge_audit::AuditLogStoreError) -> Self {
        match error {
            aster_forge_audit::AuditLogStoreError::Database(error) => Self::Database(error),
            other @ (aster_forge_audit::AuditLogStoreError::InvalidEntry { .. }
            | aster_forge_audit::AuditLogStoreError::IdempotencyConflict
            | aster_forge_audit::AuditLogStoreError::Clock(_)
            | aster_forge_audit::AuditLogStoreError::AfterInsert(_)) => {
                Self::EmailCode(EmailCodeError::Audit(other))
            }
        }
    }
}

impl From<crate::verification::VerificationStoreError> for MfaStoreError {
    fn from(error: crate::verification::VerificationStoreError) -> Self {
        use crate::verification::VerificationStoreError as E;
        match error {
            E::Database(error) => Self::Database(error),
            E::Clock(problem) => Self::Clock(problem),
            other @ (E::InvalidEntry { .. } | E::AccountNotHeld) => {
                Self::EmailCode(EmailCodeError::Tokens(other))
            }
        }
    }
}

impl From<crate::accounts::AccountStoreError> for MfaStoreError {
    fn from(error: crate::accounts::AccountStoreError) -> Self {
        match error {
            crate::accounts::AccountStoreError::Database(error) => Self::Database(error),
            other @ (crate::accounts::AccountStoreError::CorruptRow { .. }
            | crate::accounts::AccountStoreError::SessionVersionExhausted { .. }
            | crate::accounts::AccountStoreError::GeneratedKeyTaken
            | crate::accounts::AccountStoreError::CursorOrderMismatch { .. }
            | crate::accounts::AccountStoreError::Clock(_)
            | crate::accounts::AccountStoreError::AfterInsert(_)
            | crate::accounts::AccountStoreError::ClaimLost
            | crate::accounts::AccountStoreError::LifecycleMismatch
            | crate::accounts::AccountStoreError::Signing(_)) => {
                Self::EmailCode(EmailCodeError::Accounts(other))
            }
            #[cfg(feature = "invitations")]
            other @ crate::accounts::AccountStoreError::CorruptInvitation { .. } => {
                Self::EmailCode(EmailCodeError::Accounts(other))
            }
        }
    }
}

pub(crate) type Result<T> = std::result::Result<T, MfaStoreError>;

pub(super) fn database(error: sea_orm::DbErr) -> MfaStoreError {
    MfaStoreError::Database(DbError::from(error))
}
