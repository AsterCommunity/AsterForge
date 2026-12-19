//! The executor's writes of an account's row: every [`Write`] the lifecycle decides, keeping the
//! held account current. The account flows' executor calls it for each one.

use aster_forge_validation::email::NormalizedEmail;
use chrono::{DateTime, Utc};

use super::effect::{AddressStanding, Write};
use crate::accounts::held::HoldsAccount;
use crate::accounts::rows::row_write::{self as rows, RowWrite};
use crate::accounts::{AccountStore, AccountStoreError, Result};

/// What writing a new address did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AddressWrite {
    /// The account has the address.
    Done,
    /// Another account has it: nothing was written (on `PostgreSQL` the transaction is aborted
    /// and must roll back).
    Taken,
}

impl AccountStore {
    /// Writes `write` to the row of the account `held` locks. [`AddressWrite::Taken`] when an
    /// address's unique index refused it: another account took the address meanwhile, and
    /// nothing was written.
    ///
    /// One statement for every write: the arms only pick the [`RowWrite`], so the future and its
    /// poll frame hold one statement's future, not one per arm (#759).
    pub(crate) async fn write_in<H: HoldsAccount>(
        &self,
        held: &mut H,
        write: &Write<'_>,
    ) -> Result<AddressWrite> {
        let at = held.read_at();
        let row = match write {
            // The insert gives the lock: it is never a write of a held account.
            Write::Create { .. } => return Err(AccountStoreError::LifecycleMismatch),
            Write::PasswordDue { to } => RowWrite::PasswordDue(*to),
            Write::TemporaryPassword(hash) => RowWrite::TemporaryPassword { hash },
            Write::Password(hash) => RowWrite::OwnPassword(hash),
            Write::Reset(hash) => RowWrite::Reset(hash),
            Write::Status(status) => RowWrite::Status(*status),
            Write::Activate => RowWrite::Activate,
            Write::Rename(to) => RowWrite::Rename(to.as_str()),
            Write::Email { address, standing } => email_row(address, *standing, at),
            Write::Prove => RowWrite::Prove,
            Write::Unprove => RowWrite::Unprove,
            Write::PendingEmail(address) => {
                RowWrite::PendingEmail(address.map(NormalizedEmail::as_str))
            }
            Write::FinishAccessReview => RowWrite::FinishAccessReview,
        };
        if write_row(held, &row).await? == AddressWrite::Taken {
            return Ok(AddressWrite::Taken);
        }
        row.apply(held.held_mut(), at);
        Ok(AddressWrite::Done)
    }
}

/// The row write giving an account `address` with `standing`, at `at`.
fn email_row(
    address: &NormalizedEmail,
    standing: AddressStanding,
    at: DateTime<Utc>,
) -> RowWrite<'_> {
    RowWrite::Email {
        address: address.as_str(),
        proven_at: (standing == AddressStanding::Proven).then_some(at),
        keep_awaiting: standing == AddressStanding::KeepAwaiting,
    }
}

/// Writes `row` to the row of the account `held` locks. [`AddressWrite::Taken`] when a unique
/// index refused an address: only [`RowWrite::Email`] writes one.
async fn write_row<H: HoldsAccount>(held: &H, row: &RowWrite<'_>) -> Result<AddressWrite> {
    match rows::write(&held.transaction(), held.held().id(), row, held.read_at()).await {
        Ok(()) => Ok(AddressWrite::Done),
        Err(AccountStoreError::Database(error))
            if matches!(row, RowWrite::Email { .. })
                && error.database_error_kind()
                    == Some(aster_forge_db::DatabaseErrorKind::UniqueConstraint) =>
        {
            Ok(AddressWrite::Taken)
        }
        Err(error) => Err(error),
    }
}
