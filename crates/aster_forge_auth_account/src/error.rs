//! Errors of the account flows. Rejections that clients must not tell apart
//! are outcomes, not errors.

use aster_forge_auth::PasswordWorkError;
use aster_forge_db::DbError;
use aster_forge_db::verification::VerificationError;

/// Infrastructure failures of a flow.
///
/// The flow's transaction did not commit, with one exception:
/// [`FlowError::Database`] carrying a commit whose outcome is unknown
/// (`DbError::commit_outcome_is_unknown`), where the commit may have taken
/// effect (a password set, a token consumed). Treat that as "maybe applied":
/// do not report the action as not done, and let the user retry or re-check.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum FlowError<E> {
    /// The product's ports failed; their error is returned unchanged.
    #[error("account port failed")]
    Ports(#[source] E),
    /// The verification store failed.
    #[error(transparent)]
    Verification(VerificationError),
    /// A database operation failed: a statement, or a transaction that could
    /// not begin, commit or roll back (see the type docs for an unknown
    /// commit outcome).
    #[error(transparent)]
    Database(DbError),
    /// Hashing a new password failed.
    #[error("password hashing failed")]
    Password(#[source] PasswordWorkError),
    /// The external-auth flow store failed (a missing Forge migration).
    #[error(transparent)]
    ExternalStore(aster_forge_db::external_auth::ExternalAuthStoreError),
    /// An account id did not fit a verification subject (empty, over 191
    /// bytes, surrounding whitespace or control characters).
    #[error("account id is not a valid verification subject")]
    InvalidAccountId,
}

impl<E> From<DbError> for FlowError<E> {
    fn from(error: DbError) -> Self {
        Self::Database(error)
    }
}

impl<E> From<VerificationError> for FlowError<E> {
    fn from(error: VerificationError) -> Self {
        Self::Verification(error)
    }
}

/// A submitted address that is not a valid email address. Reporting it does
/// not reveal anything about accounts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("invalid email address")]
pub struct InvalidEmail;

/// An [`crate::AccountFlowPolicy`] with a duration outside one second to 30
/// days.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("invalid account flow policy: {field}")]
pub struct InvalidPolicy {
    /// The offending field.
    pub field: &'static str,
}

/// Internal transaction error: a flow error, or a deliberate rollback that
/// turns into an outcome after the transaction ended.
pub(crate) enum TxError<E, R> {
    Flow(FlowError<E>),
    Rollback(R),
}

impl<E> TxError<E, std::convert::Infallible> {
    pub(crate) fn into_flow(self) -> FlowError<E> {
        match self {
            Self::Flow(error) => error,
            Self::Rollback(never) => match never {},
        }
    }
}

impl<E, R> From<DbError> for TxError<E, R> {
    fn from(error: DbError) -> Self {
        Self::Flow(FlowError::Database(error))
    }
}

impl<E, R> From<VerificationError> for TxError<E, R> {
    fn from(error: VerificationError) -> Self {
        Self::Flow(FlowError::Verification(error))
    }
}

impl<E, R> std::fmt::Display for TxError<E, R> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Flow(_) => formatter.write_str("account flow failed"),
            Self::Rollback(_) => formatter.write_str("account flow rolled back"),
        }
    }
}
