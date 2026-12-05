//! The errors of the verification token store: typed fields and problems, fixed `Display` texts.

use aster_forge_db::DbError;

/// The value a [`VerificationStoreError::InvalidEntry`] refers to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum VerificationField {
    /// The account of an account subject.
    Account,
    /// The id of a product flow subject.
    ProductFlowId,
    /// The encoded subject.
    Subject,
    /// A target's value.
    Target,
    /// A target's binding.
    Binding,
    /// A token lifetime.
    Lifetime,
    /// The number of digits of a code.
    CodeDigits,
    /// The number of attempts a code allows.
    CodeAttempts,
    /// The latest expiry the caller allows.
    NotAfter,
    /// A code hash key.
    CodeHashKey,
}

impl std::fmt::Display for VerificationField {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Account => "verification subject account",
            Self::ProductFlowId => "verification subject flow id",
            Self::Subject => "verification subject",
            Self::Target => "verification target",
            Self::Binding => "verification target binding",
            Self::Lifetime => "verification lifetime",
            Self::CodeDigits => "verification code digits",
            Self::CodeAttempts => "verification code attempts",
            Self::NotAfter => "verification not-after time",
            Self::CodeHashKey => "verification code hash key",
        })
    }
}

/// Why a [`VerificationField`] was refused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum VerificationFieldProblem {
    /// The value is empty.
    Empty,
    /// The value contains a NUL character.
    ContainsNul,
    /// The value is longer than allowed.
    TooLong {
        /// The maximum length in bytes.
        max_bytes: usize,
    },
    /// The id is zero or negative.
    NotPositive,
    /// The number is outside the allowed range.
    OutOfRange {
        /// The smallest allowed value.
        min: u64,
        /// The largest allowed value.
        max: u64,
    },
    /// The time is not after the store's current time: the token would be born expired.
    NotInTheFuture,
    /// The time is one no backend stores the same way, per the shared check
    /// ([`aster_forge_utils::time::storable`]): a time inside a leap second.
    Timestamp(aster_forge_utils::time::TimestampProblem),
}

impl std::fmt::Display for VerificationFieldProblem {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => formatter.write_str("must not be empty"),
            Self::ContainsNul => formatter.write_str("must not contain NUL"),
            Self::TooLong { max_bytes } => write!(formatter, "must be at most {max_bytes} bytes"),
            Self::NotPositive => formatter.write_str("must be positive"),
            Self::OutOfRange { min, max } => write!(formatter, "must be between {min} and {max}"),
            Self::NotInTheFuture => formatter.write_str("must lie after the current time"),
            Self::Timestamp(problem) => std::fmt::Display::fmt(problem, formatter),
        }
    }
}

/// Errors of the [`super::VerificationTokenStore`]. `Display` never shows secrets, codes, targets
/// or driver text: the sources carry the details.
///
/// A refused token (unknown, expired, used, superseded, exhausted, or for another purpose or
/// subject) is never an error: it is `None` or [`super::CodeVerdict::Rejected`].
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum VerificationStoreError {
    /// A request value was refused; nothing was written.
    #[error("{field} {problem}")]
    InvalidEntry {
        /// The refused value.
        field: VerificationField,
        /// Why it was refused.
        problem: VerificationFieldProblem,
    },
    /// The subject is an account subject, and the transaction does not hold that account's lock
    /// (another account, or none): the product must lock the account first.
    #[error("the verification subject's account is not the one the transaction locked")]
    AccountNotHeld,
    /// The clock reads a time the store cannot use ([`aster_forge_utils::time::stored_now`]:
    /// before the epoch, after [`aster_forge_utils::time::LATEST_STORABLE`], or breaking the
    /// `Clock` contract); or a token's expiry derived from it would pass that.
    #[error("the clock is outside the range verification tokens can use")]
    Clock,
    /// A database operation failed. The [`DbError`] (its `source()`) carries Forge's
    /// classification.
    #[error("the verification token database operation failed")]
    Database(#[from] DbError),
}

/// The result type of the verification token store.
pub(super) type Result<T> = std::result::Result<T, VerificationStoreError>;

pub(super) const fn invalid(
    field: VerificationField,
    problem: VerificationFieldProblem,
) -> VerificationStoreError {
    VerificationStoreError::InvalidEntry { field, problem }
}
