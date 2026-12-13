//! [`AccountStoreError`].

use aster_forge_db::DbError;
use aster_forge_db::lock::StampError;
use aster_forge_utils::time::TimestampProblem;

use super::list::AccountOrder;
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
        /// What is wrong with the column's value.
        #[source]
        problem: CorruptValue,
    },
    /// The account's session version cannot advance any further.
    #[error("the session version of account {account} is exhausted")]
    SessionVersionExhausted {
        /// The account.
        account: AccountId,
    },
    /// Twice, a new account's insert was refused although neither its username nor its address
    /// was taken: a key the store generates was. That is the id when the table's sequence lags
    /// behind ids written explicitly (`PostgreSQL`, after a copy that did not set it), or the
    /// public id. Nothing was written. Retryable: each attempt draws new keys.
    #[error("the generated keys of a new account were taken")]
    GeneratedKeyTaken,
    /// A page's cursor is a position in another order than the page asks for. Nothing was read.
    #[error("the cursor belongs to another order")]
    CursorOrderMismatch {
        /// The cursor's order.
        cursor: AccountOrder,
        /// The page's order.
        query: AccountOrder,
    },
    /// The clock, read after the account's lock, gives a time the store cannot use.
    #[error("the clock is outside the range accounts can use")]
    Clock(#[source] TimestampProblem),
    /// **A row was written**, then setting its times failed. Return the error, so the transaction
    /// rolls back. `StampError::Database` may be retryable.
    #[error("the new account's times could not be set")]
    AfterInsert(#[source] StampError),
    /// The username row a creation claimed was not there to hold: nothing was held. Return it, so
    /// the transaction rolls back.
    #[error("the claimed username could not be held")]
    ClaimLost,
    /// The account lifecycle decided something the store can't carry out (a sign-in's decision
    /// that asks for a fact or writes), or the write left the account in another state than the
    /// decision named. A bug in Forge: return it so the transaction rolls back.
    #[error("the account lifecycle's decision doesn't fit the account store")]
    LifecycleMismatch,
    /// A stored invitation row holds a value the store never writes; only that invitation is
    /// affected.
    #[cfg(feature = "invitations")]
    #[error("invitation {invitation} has an invalid {column} in its row")]
    CorruptInvitation {
        /// The invitation.
        invitation: super::InvitationId,
        /// The column.
        column: &'static str,
    },
    /// A database operation failed. The [`DbError`] (its `source()`) carries Forge's
    /// classification.
    #[error("the account database operation failed")]
    Database(#[from] DbError),
    /// Signing a session's tokens failed (a key of the wrong size, a token over the domain's
    /// budget). Nothing was written: return it so the transaction rolls back.
    #[error("the session's tokens could not be signed")]
    Signing(#[source] crate::AuthError),
}

/// What is wrong with the value in an [`AccountStoreError::CorruptRow`]'s column. `Display`
/// never shows the value.
#[derive(Debug, thiserror::Error)]
pub enum CorruptValue {
    /// A value the store never writes, or a combination of values it never writes together.
    #[error("the store never writes this value")]
    Unwritten,
    /// Not an account public id.
    #[error("the value is not an account public id")]
    PublicId(#[source] crate::AccountPublicIdError),
    /// Not an email address. The source's `Debug` redacts the input.
    #[error("the value is not an email address")]
    Address(#[source] aster_forge_validation::ValidationError),
    /// A number outside the range the store reads it into.
    #[error("the value is out of range")]
    OutOfRange(#[source] std::num::TryFromIntError),
}

impl AccountStoreError {
    /// Whether running the whole transaction again may succeed (a deadlock, a lock timeout, or
    /// generated keys that were taken):
    /// the predicate for `aster_forge_db`'s retrying boundaries.
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Database(error) | Self::AfterInsert(StampError::Database(error)) => {
                error.is_retryable()
            }
            Self::GeneratedKeyTaken => true,
            Self::CorruptRow { .. }
            | Self::SessionVersionExhausted { .. }
            | Self::CursorOrderMismatch { .. }
            | Self::Clock(_)
            | Self::AfterInsert(StampError::Clock(_) | StampError::RowGone)
            | Self::ClaimLost
            | Self::LifecycleMismatch
            | Self::Signing(_) => false,
            #[cfg(feature = "invitations")]
            Self::CorruptInvitation { .. } => false,
        }
    }
}

impl From<sea_orm::DbErr> for AccountStoreError {
    fn from(error: sea_orm::DbErr) -> Self {
        Self::Database(DbError::from(error))
    }
}

pub(crate) type Result<T> = std::result::Result<T, AccountStoreError>;
