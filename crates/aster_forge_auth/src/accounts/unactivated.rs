//! The account store's part of removing accounts that never activated (feature `account-flows`):
//! the candidates, the lock that skips an account another transaction holds, and the removal.
//! `AccountFlows::delete_unactivated` runs them, with the product's hook in between.

use aster_forge_db::clock::WaitBound;
use chrono::{DateTime, Utc};

use super::error::{AccountStoreError, Result};
use super::held::{AccountLock, Held};
use super::model::EmailStanding;
use super::rows;
use super::store::AccountStore;
use crate::account::stage::{NoAccount, Open, Token};
use crate::{AccountId, AuthTxn};

impl AccountStore {
    /// The time the removal judges windows by: read without a lock, as the candidates' read is.
    pub(crate) fn removal_time(&self) -> Result<DateTime<Utc>> {
        self.clock()
            .now_unlocked(WaitBound::RowLocksOf(
                "an activation or a resend that holds the account",
            ))
            .map_err(AccountStoreError::Clock)
    }

    /// The live accounts awaiting activation whose registration window ended at or before `now`,
    /// after `after` in id order, at most `limit`. A plain read: the removal judges each again
    /// under its lock. Imported accounts have no window end and are never among them.
    pub(crate) async fn unactivated_candidates(
        &self,
        now: DateTime<Utc>,
        after: Option<AccountId>,
        limit: u64,
    ) -> Result<Vec<AccountId>> {
        rows::unactivated(self.connection(), now, after, limit).await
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

    /// Whether the held account's registration window has ended without an activation: still
    /// awaiting activation, and its window's end ([`Account::registration_expires_at`]) at or
    /// before the lock's time. An account without one (imported) never qualifies.
    ///
    /// [`Account::registration_expires_at`]: super::Account::registration_expires_at
    pub(crate) fn window_passed<S>(held: &Held<'_, S>) -> bool {
        let account = held.account();
        matches!(account.standing(), EmailStanding::AwaitingActivation)
            && account
                .registration_expires_at()
                .is_some_and(|end| end <= held.locked_at())
    }

    /// Deletes the held account's row for good, at the last stage, after the product's rows and
    /// Forge's own rows of it are gone: an account that never activated, judged under this lock
    /// ([`Self::window_passed`]). Whether it deleted the row.
    ///
    /// A key into the account table that the product did not remove first refuses the delete
    /// (`RESTRICT`): [`AccountStoreError::Database`], a foreign-key violation; return it so the
    /// transaction rolls back.
    pub(crate) async fn remove_unactivated_in(held: Held<'_, Token>) -> Result<bool> {
        rows::remove(&held.auth().transaction(), held.account().id()).await
    }
}
