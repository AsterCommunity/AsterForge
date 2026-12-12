//! The executor's writes of an account's row: every [`Write`] the lifecycle decides, keeping the
//! held account current. The account flows' executor calls it for each one.

use aster_forge_validation::email::NormalizedEmail;
use chrono::{DateTime, Utc};

use super::effect::{AddressStanding, Write};
use super::state::Password;
use crate::accounts::held::sealed::HoldsAccount;
use crate::accounts::model::{Account, EmailStanding};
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
            Write::PasswordDue { to } => RowWrite::MustChangePassword(to.must_change()),
            Write::TemporaryPassword(hash) => RowWrite::TemporaryPassword { hash },
            Write::Status(status) => RowWrite::Status(*status),
            Write::Activate => RowWrite::Activate,
            Write::Rename(to) => RowWrite::Rename(to.as_str()),
            Write::Email { address, standing } => email_row(address, *standing, at),
            Write::Prove => RowWrite::Prove,
            Write::FinishAccessReview => RowWrite::FinishAccessReview,
        };
        if write_row(held, &row).await? == AddressWrite::Taken {
            return Ok(AddressWrite::Taken);
        }
        let account = held.held_mut();
        match write {
            Write::Create { .. } => return Err(AccountStoreError::LifecycleMismatch),
            Write::PasswordDue { to } => account.password = *to,
            Write::TemporaryPassword(_) => account.password = Password::Temporary,
            Write::Status(status) => account.status = *status,
            Write::Activate => {
                account.standing = EmailStanding::Assumed;
                account.registration_expires_at = None;
            }
            Write::Rename(to) => to.as_str().clone_into(&mut account.username),
            Write::Email { address, standing } => hold_email(account, address, *standing, at),
            Write::Prove => prove(account, at),
            Write::FinishAccessReview => account.access_review_due = false,
        }
        Ok(AddressWrite::Done)
    }

    /// Gives the held account `address`, nothing pending, with `standing` (proven now, assumed,
    /// or kept awaiting activation). [`AddressWrite::Taken`] when the address's unique index
    /// refuses it: another account took it meanwhile.
    pub(crate) async fn set_email_in<H: HoldsAccount>(
        &self,
        held: &mut H,
        address: &NormalizedEmail,
        standing: AddressStanding,
    ) -> Result<AddressWrite> {
        let at = held.read_at();
        if write_row(held, &email_row(address, standing, at)).await? == AddressWrite::Taken {
            return Ok(AddressWrite::Taken);
        }
        hold_email(held.held_mut(), address, standing, at);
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

/// The held account after [`email_row`] was written.
fn hold_email(
    account: &mut Account,
    address: &NormalizedEmail,
    standing: AddressStanding,
    at: DateTime<Utc>,
) {
    address.as_str().clone_into(&mut account.email);
    account.pending_email = false;
    match standing {
        AddressStanding::Proven => account.standing = EmailStanding::Proven { at },
        AddressStanding::Assumed => account.standing = EmailStanding::Assumed,
        AddressStanding::KeepAwaiting => {}
    }
}

/// The held account after [`RowWrite::Prove`] was written at `at`.
fn prove(account: &mut Account, at: DateTime<Utc>) {
    account.standing = EmailStanding::Proven { at };
    account.registration_expires_at = None;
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
