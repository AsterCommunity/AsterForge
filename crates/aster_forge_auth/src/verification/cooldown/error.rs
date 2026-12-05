//! The errors of the cooldown store: typed fields, fixed `Display` texts.

use aster_forge_db::DbError;

use crate::verification::VerificationFieldProblem;

/// The value a [`CooldownStoreError::InvalidEntry`] refers to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum CooldownField {
    /// A cooldown period.
    Period,
    /// The subjects of one start.
    Subjects,
}

impl std::fmt::Display for CooldownField {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Period => "cooldown period",
            Self::Subjects => "cooldown subjects",
        })
    }
}

/// Errors of the [`super::CooldownStore`]. `Display` never shows a subject, a digest or driver
/// text: the sources carry the details.
///
/// A running cooldown is never an error: it is [`super::CooldownDecision::CoolingDown`].
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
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
    /// The clock reads a time the store cannot use ([`aster_forge_utils::time::stored_now`]:
    /// before the epoch, after [`aster_forge_utils::time::LATEST_STORABLE`], or breaking the
    /// `Clock` contract); or the end of a cooldown started now would pass that.
    #[error("the clock is outside the range cooldowns can use")]
    Clock,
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
