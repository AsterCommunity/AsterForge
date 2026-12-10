//! The account store's side of an administrative change (feature `flows`): the writes of the
//! target's row, under the administrator's lock. The account flows (`AccountFlows::administer_in`)
//! decide which change runs; these keep the held account current.

use aster_forge_validation::identity::username::Username;

use super::held::sealed::HoldsAccount;
use super::holds::{self, Claim};
use super::model::{AccountStatus, EmailStanding};
use super::rows::flow_writes::{self as rows, RowWrite};
use super::{AccountStore, AdminHeld, DeletedAccount, DeletedHeld, Result};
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

    /// "Reset sign-in" on the target: no password (nor a change due), nothing pending, awaiting
    /// a claim (design §2.7). The account flows remove everything else that gives access.
    pub(crate) async fn reset_sign_in_in<S>(&self, held: &mut AdminHeld<'_, S>) -> Result<()> {
        write(held, &RowWrite::ResetSignIn).await?;
        let account = held.held_mut();
        account.has_password = false;
        account.must_change_password = false;
        account.standing = EmailStanding::AwaitingClaim;
        account.registration_expires_at = None;
        Ok(())
    }

    /// A claim of the held account, which awaits one, through an external identity: assumed
    /// (`proven` is the account flows' proof instead, when this sign-in proves the address).
    pub(crate) async fn claim_assumed_in<S>(&self, held: &mut super::Held<'_, S>) -> Result<()> {
        write(held, &RowWrite::ClaimedAssumed).await?;
        held.held_mut().standing = EmailStanding::Assumed;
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

/// The name a deleted account keeps, or `~<id>`: no username policy parses it, so it never
/// collides with a name anyone registers.
pub(crate) fn released_name(id: crate::AccountId) -> String {
    format!("~{}", id.get())
}

impl AccountStore {
    /// Deletes the target's sessions and pending sign-ins, at the account stage of a deletion: a
    /// deleted account has none, and their rows would otherwise stay, keyed to it, until the
    /// cleanup.
    pub(crate) async fn delete_sessions_in(&self, held: &AdminHeld<'_>) -> Result<()> {
        rows::delete_sessions(&held.transaction(), held.held().id()).await?;
        Ok(())
    }

    /// Marks the target deleted, at the last stage of a deletion, after everything that reaches
    /// it is gone: what signs in or reaches it cleared, the status disabled, the name kept or
    /// released (`released`, to `~<id>`). The row stays for the keys that point at it. Returns
    /// what is left of it: the lock's account is the account as it was, and is not read again.
    pub(crate) async fn mark_deleted_in<S>(
        &self,
        held: AdminHeld<'_, S>,
        released: bool,
    ) -> Result<DeletedAccount> {
        let target = held.target();
        let id = target.id();
        let name = released.then(|| released_name(id));
        let at = held.read_at();
        rows::mark_deleted(&held.transaction(), id, name.as_deref(), at).await?;
        Ok(DeletedAccount {
            id,
            public_id: target.public_id(),
            username: name.unwrap_or_else(|| target.username().to_owned()),
            created_at: target.created_at(),
            deleted_at: at,
        })
    }

    /// Releases the name of a deleted account (the account flows' `release_deleted_name_in`, which
    /// asks the product and audits it): from the commit on, its old name may be registered again
    /// (the deleted account is named `~<id>`, which no username policy parses). Whether it
    /// released it: `false` when it was released before.
    pub(crate) async fn release_name_in(&self, held: &mut DeletedHeld<'_>) -> Result<bool> {
        let id = held.account().id();
        let name = released_name(id);
        let released =
            rows::release_name(&held.auth().transaction(), id, &name, held.locked_at()).await?;
        if released {
            held.account_mut().username = name;
        }
        Ok(released)
    }
}

async fn write(held: &impl HoldsAccount, write: &RowWrite<'_>) -> Result<()> {
    rows::write(&held.transaction(), held.held().id(), write, held.read_at()).await
}
