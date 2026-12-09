//! The account store's part of removing accounts that never activated (feature `account-flows`):
//! the candidates, the lock that skips an account another transaction holds, and the removal.
//! `AccountFlows::delete_unactivated` runs them, with the product's hook in between.

use aster_forge_db::clock::WaitBound;
use chrono::TimeDelta;

use super::error::{AccountStoreError, Result};
use super::held::{AccountLock, Held};
use super::rows;
use super::store::AccountStore;
use crate::account::stage::{NoAccount, Open, Token};
use crate::{AccountId, AuthTxn};

impl AccountStore {
    /// The live accounts awaiting activation whose window has passed (created at or before now
    /// minus the window), in id order, at most `limit`. A plain read: the removal judges each
    /// again under its lock.
    pub(crate) async fn unactivated_candidates(&self, limit: u64) -> Result<Vec<AccountId>> {
        let now = self
            .clock()
            .now_unlocked(WaitBound::RowLocksOf(
                "an activation or a resend that holds the account",
            ))
            .map_err(AccountStoreError::Clock)?;
        let before = now - TimeDelta::seconds(self.window().get::<i64>());
        rows::unactivated(self.connection(), before, limit).await
    }

    /// Locks the live account `id` unless another transaction holds it (`SKIP LOCKED`; `SQLite`
    /// holds the writer lock), and reads the clock after the lock: `None` when it is held, gone
    /// or deleted.
    pub(crate) async fn lock_unless_held<'t>(
        &self,
        auth: AuthTxn<'t, Open, NoAccount>,
        id: AccountId,
    ) -> Result<Option<Held<'t>>> {
        if rows::lock_unheld(&auth.transaction(), [id.get()])
            .await?
            .is_empty()
        {
            return Ok(None);
        }
        Ok(match self.lock(auth, id).await? {
            AccountLock::Held(held) => Some(held),
            AccountLock::NotFound => None,
        })
    }

    /// Whether the held account never activated within the window: still awaiting activation,
    /// and created at or before its lock's time minus the window.
    pub(crate) fn window_passed<S>(&self, held: &Held<'_, S>) -> bool {
        let account = held.account();
        matches!(
            account.standing(),
            super::model::EmailStanding::AwaitingActivation
        ) && account.created_at() + TimeDelta::seconds(self.window().get::<i64>())
            <= held.locked_at()
    }

    /// Deletes the held account's row for good, at the last stage, after the product's rows and
    /// Forge's own rows of it are gone: an account that never activated, judged under this lock
    /// ([`Self::window_passed`]).
    ///
    /// A key into the account table that the product did not remove first refuses the delete
    /// (`RESTRICT`): [`AccountStoreError::Database`], a foreign-key violation; return it so the
    /// transaction rolls back.
    pub(crate) async fn remove_unactivated_in(&self, held: Held<'_, Token>) -> Result<()> {
        rows::remove(&held.auth().transaction(), held.account().id()).await
    }
}
