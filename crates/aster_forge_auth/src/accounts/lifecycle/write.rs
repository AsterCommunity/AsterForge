//! The executor's writes of an account's row: every [`Write`] the lifecycle decides, keeping the
//! held account current. The account flows' executor calls it for each one; the account store's
//! own events ([`super::Event::FinishAccessReview`]) too.

use aster_forge_validation::email::NormalizedEmail;

use super::effect::Write;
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
            Write::RequirePasswordChange => {
                row(held, RowWrite::RequirePasswordChange).await?;
                let account = held.held_mut();
                account.password = if account.password.is_set() {
                    Password::Temporary
                } else {
                    Password::NoneMustChange
                };
            }
            Write::TemporaryPassword(hash) => {
                row(held, RowWrite::TemporaryPassword { hash }).await?;
                held.held_mut().password = Password::Temporary;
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
            Write::AssumedEmail(address) => return self.set_email_in(held, address, false).await,
            Write::FinishAccessReview => {
                let (id, at) = (held.held().id(), held.read_at());
                crate::accounts::rows::clear_access_review(&held.transaction(), id, at).await?;
                held.held_mut().access_review_due = false;
            }
        }
        Ok(AddressWrite::Done)
    }

    /// Gives the held account `address`, nothing pending: proven now when its mailbox confirmed
    /// it (`proven`), else assumed (an administrator's change), an account awaiting activation
    /// keeping that standing. [`AddressWrite::Taken`] when the address's unique index
    /// refuses it: another account took it meanwhile.
    pub(crate) async fn set_email_in<H: HoldsAccount>(
        &self,
        held: &mut H,
        address: &NormalizedEmail,
        proven: bool,
    ) -> Result<AddressWrite> {
        let (id, at) = (held.held().id(), held.read_at());
        let keep_awaiting =
            !proven && matches!(held.held().standing(), EmailStanding::AwaitingActivation);
        let write = RowWrite::Email {
            address: address.as_str(),
            proven_at: proven.then_some(at),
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
        if !keep_awaiting {
            account.standing = if proven {
                EmailStanding::Proven { at }
            } else {
                EmailStanding::Assumed
            };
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
