//! Errors of the account flows, and the one transaction runner they share.
//!
//! Rejections that clients must not tell apart are outcomes, not errors. A
//! flow step that refuses inside its transaction aborts with
//! [`Abort::Rollback`] carrying the outcome; [`transact`] rolls back and
//! returns it, so every flow maps rollbacks to responses in one place.

use aster_forge_auth::PasswordWorkError;
use aster_forge_db::DbError;
use aster_forge_db::external_auth::{ExternalAuthStoreError, InvalidAccountKey};
use aster_forge_db::transaction::with_transaction;
use aster_forge_db::verification::VerificationError;
use sea_orm::{DatabaseConnection, DatabaseTransaction};

/// Infrastructure failures of a flow.
///
/// The flow's transaction did not commit, with one exception:
/// [`FlowError::Database`] carrying a commit whose outcome is unknown
/// (`DbError::commit_outcome_is_unknown`), where the commit may have taken
/// effect (a password set, a token consumed). Treat that as "maybe applied":
/// do not report the action as not done, and let the user retry or re-check.
///
/// The variants Forge builds carry no secret, address or account id, and the
/// `Display` message of every variant is fixed. [`FlowError::Ports`] wraps the
/// product's error unchanged: its source (and the `Debug` output and error
/// chain through it) holds whatever the product put there, so log the chain
/// only as far as the product's own errors are safe to log.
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
    ExternalStore(ExternalAuthStoreError),
    /// An account id's `Display` form did not fit a stored key (empty, over
    /// 191 bytes, surrounding whitespace or control characters), or a stored
    /// key did not parse back into an account id.
    #[error("account id does not fit a stored key")]
    InvalidAccountId,
}

impl<E> From<DbError> for FlowError<E> {
    fn from(error: DbError) -> Self {
        Self::Database(error)
    }
}

impl<E> From<VerificationError> for FlowError<E> {
    fn from(error: VerificationError) -> Self {
        match error {
            VerificationError::Database(error) => Self::Database(error),
            other => Self::Verification(other),
        }
    }
}

impl<E> From<ExternalAuthStoreError> for FlowError<E> {
    fn from(error: ExternalAuthStoreError) -> Self {
        match error {
            ExternalAuthStoreError::Database(error) => Self::Database(error),
            other => Self::ExternalStore(other),
        }
    }
}

impl<E> From<InvalidAccountKey> for FlowError<E> {
    fn from(_: InvalidAccountKey) -> Self {
        Self::InvalidAccountId
    }
}

/// Why a flow step left its transaction early.
pub(crate) enum Abort<E, R> {
    /// An infrastructure failure: the flow fails with it.
    Fail(FlowError<E>),
    /// A deliberate refusal: roll back, then answer `R`.
    Rollback(R),
}

impl<E, R> Abort<E, R> {
    /// The product's port failed.
    pub(crate) const fn ports(error: E) -> Self {
        Self::Fail(FlowError::Ports(error))
    }
}

impl<E, R> From<FlowError<E>> for Abort<E, R> {
    fn from(error: FlowError<E>) -> Self {
        Self::Fail(error)
    }
}

macro_rules! abort_from {
    ($($error:ty),*) => {$(
        impl<E, R> From<$error> for Abort<E, R> {
            fn from(error: $error) -> Self {
                Self::Fail(error.into())
            }
        }
    )*};
}

abort_from!(
    DbError,
    VerificationError,
    ExternalAuthStoreError,
    InvalidAccountKey
);

impl<E, R> std::fmt::Display for Abort<E, R> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Fail(_) => formatter.write_str("account flow failed"),
            Self::Rollback(_) => formatter.write_str("account flow rolled back"),
        }
    }
}

/// Runs `work` in one transaction on `db`: commits its value, or rolls back
/// and answers `rolled_back(reason)` for an [`Abort::Rollback`].
pub(crate) async fn transact<T, E, R, F>(
    db: &DatabaseConnection,
    work: F,
    rolled_back: impl FnOnce(R) -> T,
) -> Result<T, FlowError<E>>
where
    F: for<'txn> AsyncFnOnce(&'txn DatabaseTransaction) -> Result<T, Abort<E, R>>,
{
    match with_transaction(db, work).await {
        Ok(value) => Ok(value),
        Err(Abort::Rollback(reason)) => Ok(rolled_back(reason)),
        Err(Abort::Fail(error)) => Err(error),
    }
}
