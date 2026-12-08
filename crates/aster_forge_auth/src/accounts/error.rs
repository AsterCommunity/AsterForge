//! [`AccountStoreError`].

use aster_forge_db::DbError;
use aster_forge_db::lock::StampError;
use aster_forge_utils::time::TimestampProblem;

use crate::AccountId;

/// Errors of [`AccountStore`](super::AccountStore). `Display` never shows a username, an address,
/// a hash or driver text: the sources carry the details.
///
/// A missing account, a taken name and a session that ended are outcomes, not errors.
#[derive(Debug, thiserror::Error)]
pub enum AccountStoreError {
    /// A stored account row holds a value the store never writes; only that account is affected.
    #[error("account {account} has an invalid {column} in its row")]
    CorruptRow {
        /// The account.
        account: AccountId,
        /// The column.
        column: &'static str,
    },
    /// The account's session version cannot advance any further.
    #[error("the session version of account {account} is exhausted")]
    SessionVersionExhausted {
        /// The account.
        account: AccountId,
    },
    /// Every public id generated for a new account was already taken (UUID v4 collisions, which
    /// no healthy random source produces). Nothing was written.
    #[error("the public ids generated for a new account were taken")]
    PublicIdCollision,
    /// The clock, read after the account's lock, gives a time the store cannot use.
    #[error("the clock is outside the range accounts can use")]
    Clock(#[source] TimestampProblem),
    /// **A row was written**, then setting its times failed. Return the error, so the transaction
    /// rolls back. `StampError::Database` may be retryable.
    #[error("the new account's times could not be set")]
    AfterInsert(#[source] StampError),
    /// A database operation failed. The [`DbError`] (its `source()`) carries Forge's
    /// classification.
    #[error("the account database operation failed")]
    Database(#[from] DbError),
}

impl AccountStoreError {
    /// Whether running the whole transaction again may succeed (a deadlock or a lock timeout):
    /// the predicate for `aster_forge_db`'s retrying boundaries.
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Database(error) | Self::AfterInsert(StampError::Database(error)) => {
                error.is_retryable()
            }
            _ => false,
        }
    }
}

impl From<sea_orm::DbErr> for AccountStoreError {
    fn from(error: sea_orm::DbErr) -> Self {
        Self::Database(DbError::from(error))
    }
}

pub(super) type Result<T> = std::result::Result<T, AccountStoreError>;
