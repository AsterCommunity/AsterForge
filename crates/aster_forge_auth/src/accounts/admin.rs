//! The account store's side of an administrative change (feature `flows`): the writes of the
//! target's row, under the administrator's lock. The account flows (`AccountFlows::administer_in`)
//! decide which change runs; these keep the held account current.

use aster_forge_validation::identity::username::Username;

use super::held::sealed::HoldsAccount as _;
use super::holds::{self, Claim};
use super::model::{AccountStatus, EmailStanding};
use super::rows::admin::{self as rows, RowWrite};
use super::{AccountStore, AdminHeld, Result};
use crate::credentials::PasswordHash;

/// What a rename did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Renamed {
    /// The name is free, and claimed for this transaction.
    Done,
    /// The name is the account's already: nothing was written.
    Same,
    /// Another account, live or deleted, or a registration's hold has the name.
    Taken,
}

impl AccountStore {
    /// A password change is due for the target: its next sessions are restricted to it.
    pub(crate) async fn require_password_change_in<S>(
        &self,
        held: &mut AdminHeld<'_, S>,
    ) -> Result<()> {
        write(held, &RowWrite::RequirePasswordChange).await?;
        held.held_mut().must_change_password = true;
        Ok(())
    }

    /// Sets a temporary password on the target, with a password change due: an account awaiting
    /// a claim becomes assumed (an administrator can waive the proof of the address, not supply it).
    pub(crate) async fn set_temporary_password_in<S>(
        &self,
        held: &mut AdminHeld<'_, S>,
        hash: &PasswordHash,
    ) -> Result<()> {
        let claimed = matches!(held.held().standing(), EmailStanding::AwaitingClaim);
        write(held, &RowWrite::TemporaryPassword { hash, claimed }).await?;
        let account = held.held_mut();
        account.has_password = true;
        account.must_change_password = true;
        // An administrator can waive the proof of the address, not supply it (design §1.3).
        if claimed {
            account.standing = EmailStanding::Assumed;
        }
        Ok(())
    }

    /// Sets the target's status.
    pub(crate) async fn set_status_in<S>(
        &self,
        held: &mut AdminHeld<'_, S>,
        status: AccountStatus,
    ) -> Result<()> {
        write(held, &RowWrite::Status(status)).await?;
        held.held_mut().status = status;
        Ok(())
    }

    /// Activates the target, which awaits activation: assumed (an administrator can waive the proof
    /// of the address, not supply it), out of its registration window, so the removal leaves it
    /// alone.
    pub(crate) async fn activate_in<S>(&self, held: &mut AdminHeld<'_, S>) -> Result<()> {
        write(held, &RowWrite::Activate).await?;
        let account = held.held_mut();
        account.standing = EmailStanding::Assumed;
        account.registration_expires_at = None;
        Ok(())
    }

    /// Claims `to` for a rename of the target, exactly as `create` claims a name, before any
    /// write: a name another account has (live or deleted, by a locking read) or a registration
    /// holds is [`Renamed::Taken`], and a concurrent registration or rename of it waits for this
    /// transaction. [`Renamed::Same`] when it is the target's own.
    pub(crate) async fn claim_name_in<S>(
        &self,
        held: &AdminHeld<'_, S>,
        to: &Username,
    ) -> Result<Renamed> {
        if held.held().username() == to.as_str() {
            return Ok(Renamed::Same);
        }
        let txn = held.transaction();
        if let Claim::Held = holds::claim(&txn, &self.clock, to.as_str()).await? {
            return Ok(Renamed::Taken);
        }
        if rows::name_taken(&txn, to.as_str()).await? {
            return Ok(Renamed::Taken);
        }
        Ok(Renamed::Done)
    }

    /// Renames the target to `to`, which this transaction claimed ([`Self::claim_name_in`]). The
    /// old name is free from the commit on, unless a registration's hold still has it (an
    /// account activated inside its window keeps its hold until the window ends).
    pub(crate) async fn rename_in<S>(
        &self,
        held: &mut AdminHeld<'_, S>,
        to: &Username,
    ) -> Result<()> {
        write(held, &RowWrite::Rename(to.as_str())).await?;
        to.as_str().clone_into(&mut held.held_mut().username);
        Ok(())
    }
}

async fn write<S>(held: &AdminHeld<'_, S>, write: &RowWrite<'_>) -> Result<()> {
    rows::write(&held.transaction(), held.held().id(), write, held.read_at()).await
}
