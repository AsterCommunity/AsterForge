//! The account store's side of an administrative change (feature `accounts`): the writes of the
//! target's row, under the administrator's lock. The account flows (`AccountFlows::administer_in`)
//! decide which change runs; these keep the held account current.

use aster_forge_validation::identity::username::Username;

use super::held::sealed::HoldsAccount as _;
use super::holds::{self, Claim};
use super::lifecycle::DeletedName;
use super::rows::flow_writes as rows;
use super::{AccountStore, DeletedAccount, DeletedHeld, Held, Result};
use crate::AccountId;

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
    /// Claims `to` for a rename of the target, exactly as `create_row` claims a name, before any
    /// write: a name another account has (live or deleted, by a locking read) or a registration
    /// holds is [`Renamed::Taken`], and a concurrent registration or rename of it waits for this
    /// transaction. [`Renamed::Same`] when it is the target's own.
    pub(crate) async fn claim_name_in<S>(
        &self,
        held: &Held<'_, S>,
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
}

/// The name a deleted account keeps, or `~<id>`: no username policy parses it, so it never
/// collides with a name anyone registers.
pub(crate) fn released_name(id: crate::AccountId) -> String {
    format!("~{}", id.get())
}

impl DeletedAccount {
    /// Whether its name was released (`~<id>`).
    pub(crate) fn name_released(&self) -> bool {
        self.username == released_name(self.id)
    }
}

impl AccountStore {
    /// Deletes the target's sessions and pending sign-ins, at the account stage of a deletion: a
    /// deleted account has none, and their rows would otherwise stay, keyed to it, until the
    /// cleanup.
    pub(crate) async fn delete_sessions_in(&self, held: &Held<'_>) -> Result<()> {
        rows::delete_sessions(&held.transaction(), held.held().id()).await?;
        Ok(())
    }

    /// Marks the target deleted, at the last stage of a deletion, after everything that reaches
    /// it is gone: what signs in or reaches it cleared, the status disabled, the name kept or
    /// released (`DeletedName::Released`, to `~<id>`). The row stays for the keys that point at it. Returns
    /// what is left of it: the lock's account is the account as it was, and is not read again.
    pub(crate) async fn mark_deleted_in<S>(
        &self,
        held: Held<'_, S>,
        name: DeletedName,
    ) -> Result<DeletedAccount> {
        let target = held.account();
        let id = target.id();
        let name = matches!(name, DeletedName::Released).then(|| released_name(id));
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

    /// Up to `limit` deleted accounts whose purge has not finished, with ids above `after`, in id
    /// order: the purge's reconcile.
    pub(crate) async fn unpurged(
        &self,
        after: Option<AccountId>,
        limit: u64,
    ) -> Result<Vec<AccountId>> {
        super::rows::unpurged(self.connection(), after, limit).await
    }

    /// Records, in the transaction of the account purge's last batch, that the purge of the
    /// deleted account `held` locks finished: the purge's reconcile no longer queues it.
    pub(crate) async fn mark_purged_in(&self, held: &DeletedHeld<'_>) -> Result<()> {
        rows::mark_purged(
            &held.auth().transaction(),
            held.account().id(),
            held.locked_at(),
        )
        .await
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
