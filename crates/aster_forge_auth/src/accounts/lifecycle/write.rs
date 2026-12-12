//! The executor's writes of an account's row: every [`Write`] the lifecycle decides, keeping the
//! held account current. The account flows' executor calls it for each one.

use aster_forge_validation::email::NormalizedEmail;

use super::effect::{AddressStanding, Write};
use super::state::Password;
use crate::accounts::held::sealed::HoldsAccount;
use crate::accounts::model::EmailStanding;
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
    pub(crate) async fn write_in<H: HoldsAccount>(
        &self,
        held: &mut H,
        write: &Write<'_>,
    ) -> Result<AddressWrite> {
        match write {
            // The insert gives the lock: it is never a write of a held account.
            Write::Create { .. } => return Err(AccountStoreError::LifecycleMismatch),
            Write::PasswordDue { to } => {
                row(held, RowWrite::MustChangePassword(to.must_change())).await?;
                held.held_mut().password = *to;
            }
            Write::TemporaryPassword(hash) => {
                row(held, RowWrite::TemporaryPassword { hash }).await?;
                held.held_mut().password = Password::Temporary;
            }
            Write::Password(hash) => {
                row(held, RowWrite::OwnPassword(hash)).await?;
                held.held_mut().password = Password::Set;
            }
            Write::Reset(hash) => {
                let (id, at) = (held.held().id(), held.read_at());
                crate::accounts::rows::set_reset_password(&held.transaction(), id, hash, at)
                    .await?;
                let account = held.held_mut();
                account.password = Password::Set;
                account.standing = EmailStanding::Proven { at };
                account.registration_expires_at = None;
                account.access_review_due = true;
                account.pending_email = false;
            }
            Write::Status(status) => {
                row(held, RowWrite::Status(*status)).await?;
                held.held_mut().status = *status;
            }
            Write::Activate => {
                row(held, RowWrite::Activate).await?;
                let account = held.held_mut();
                account.standing = EmailStanding::Assumed;
                account.registration_expires_at = None;
            }
            Write::Rename(to) => {
                row(held, RowWrite::Rename(to.as_str())).await?;
                to.as_str().clone_into(&mut held.held_mut().username);
            }
            Write::Email { address, standing } => {
                return self.set_email_in(held, address, *standing).await;
            }
            Write::Prove => self.prove_address_in(held).await?,
            Write::FinishAccessReview => {
                let (id, at) = (held.held().id(), held.read_at());
                crate::accounts::rows::clear_access_review(&held.transaction(), id, at).await?;
                held.held_mut().access_review_due = false;
            }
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
        let (id, at) = (held.held().id(), held.read_at());
        let keep_awaiting = standing == AddressStanding::KeepAwaiting;
        let write = RowWrite::Email {
            address: address.as_str(),
            proven_at: (standing == AddressStanding::Proven).then_some(at),
            keep_awaiting,
        };
        match rows::write(&held.transaction(), id, &write, at).await {
            Ok(()) => {}
            Err(AccountStoreError::Database(error))
                if error.database_error_kind()
                    == Some(aster_forge_db::DatabaseErrorKind::UniqueConstraint) =>
            {
                return Ok(AddressWrite::Taken);
            }
            Err(error) => return Err(error),
        }
        let account = held.held_mut();
        address.as_str().clone_into(&mut account.email);
        account.pending_email = false;
        match standing {
            AddressStanding::Proven => account.standing = EmailStanding::Proven { at },
            AddressStanding::Assumed => account.standing = EmailStanding::Assumed,
            AddressStanding::KeepAwaiting => {}
        }
        Ok(AddressWrite::Done)
    }
}

/// Writes `write` to the row of the account `held` locks.
async fn row<H: HoldsAccount>(held: &H, write: RowWrite<'_>) -> Result<()> {
    rows::write(
        &held.transaction(),
        held.held().id(),
        &write,
        held.read_at(),
    )
    .await
}
