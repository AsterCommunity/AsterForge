//! The errors of the cooldown store: typed fields, fixed `Display` texts.

use aster_forge_db::DbError;
use aster_forge_utils::time::TimestampProblem;

use crate::verification::VerificationFieldProblem;

/// The value a [`CooldownStoreError::InvalidEntry`] refers to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum CooldownField {
    /// The subjects of one take.
    Subjects,
    /// The windows of an allowance.
    Windows,
}

impl std::fmt::Display for CooldownField {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Subjects => "cooldown subjects",
            Self::Windows => "allowance windows",
        })
    }
}

/// Errors of the [`super::CooldownStore`]. `Display` never shows a subject, a digest or driver
/// text: the sources carry the details.
///
/// A used-up allowance is never an error: it is [`super::AllowanceDecision::UsedUp`].
#[derive(Debug, thiserror::Error)]
pub enum CooldownStoreError {
    /// A request value was refused; nothing was written.
    #[error("{field} {problem}")]
    InvalidEntry {
        /// The refused value.
        field: CooldownField,
        /// Why it was refused.
        problem: VerificationFieldProblem,
    },
    /// A subject is an account subject, and the transaction does not hold that account's lock
    /// (another account, or none): the product must lock the account first.
    #[error("the cooldown subject's account is not the one the transaction locked")]
    AccountNotHeld,
    /// The clock reads a time the store cannot use (a `Clock` reading:
    /// before the epoch, after [`aster_forge_utils::time::LATEST_STORABLE`], or inside a leap
    /// second); or the end of a slot taken now would pass that.
    #[error("the clock is outside the range cooldowns can use")]
    Clock(#[source] TimestampProblem),
    /// A database operation failed. The [`DbError`] (its `source()`) carries Forge's
    /// classification.
    #[error("the cooldown database operation failed")]
    Database(#[from] DbError),
}

/// The result type of the cooldown store.
pub(super) type Result<T> = std::result::Result<T, CooldownStoreError>;

pub(super) const fn invalid(
    field: CooldownField,
    problem: VerificationFieldProblem,
) -> CooldownStoreError {
    CooldownStoreError::InvalidEntry { field, problem }
}
