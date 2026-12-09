//! The account store's part of removing registrations that never activated (feature
//! `account-flows`): the expired holds in their order, the hold's lock and delete, the lock that
//! skips an account another transaction holds, and the account's removal.
//! `AccountFlows::delete_unactivated` runs them, with the product's hook in between.

use std::num::NonZeroU32;

use aster_forge_db::clock::WaitBound;
use chrono::{DateTime, Utc};

use super::error::{AccountStoreError, Result};
use super::held::{AccountLock, Held};
use super::holds::upkeep::{self, ExpiredHold};
use super::model::EmailStanding;
use super::rows;
use super::store::AccountStore;
use crate::stage::{NoAccount, Open, Token};
use crate::{AccountId, AuthTxn};

impl AccountStore {
    /// The time the run reads its expired holds by: read without a lock, as that read is. Each
    /// hold is judged again by the clock read after its lock.
    pub(crate) fn removal_time(&self) -> Result<DateTime<Utc>> {
        self.clock()
            .now_unlocked(WaitBound::RowLocksOf(
                "a registration that claims the name, or an activation that holds the account",
            ))
            .map_err(AccountStoreError::Clock)
    }

    /// Deletes up to `limit` placeholders (rows that hold no name), batch after batch.
    pub(crate) async fn delete_placeholders(&self, limit: NonZeroU32) -> Result<u64> {
        upkeep::delete_placeholders(self.connection(), limit).await
    }

    /// Up to `limit` holds expired at `now`, after `after` in the order `(held_until, username)`.
    pub(crate) async fn expired_holds(
        &self,
        now: DateTime<Utc>,
        after: Option<&ExpiredHold>,
        limit: u64,
    ) -> Result<Vec<ExpiredHold>> {
        upkeep::expired(self.connection(), now, after, limit).await
    }

    /// The first statements of a hold's release: locks the hold unless another transaction holds
    /// it (`SKIP LOCKED`), judges it under the lock (still as read, expired by the clock read
    /// after the lock), then finds the live account of its name, if any, by a plain read. The
    /// hold's lock comes before the account's, as in `create`, which claims the name before it
    /// inserts the account. `None` leaves the hold for a later run.
    pub(crate) async fn lock_expired_hold(
        &self,
        auth: &AuthTxn<'_, Open, NoAccount>,
        hold: &ExpiredHold,
    ) -> Result<Option<Option<AccountId>>> {
        let txn = auth.transaction();
        if !upkeep::lock_expired(&txn, self.clock(), hold).await? {
            return Ok(None);
        }
        Ok(Some(rows::live_id_named(&txn, &hold.username).await?))
    }

    /// Deletes the hold on `username`, which the transaction locked
    /// ([`Self::lock_expired_hold`]): the name is free from the commit on, unless an account
    /// has it.
    pub(crate) async fn delete_hold_in<S, A>(
        auth: &AuthTxn<'_, S, A>,
        username: &str,
    ) -> Result<()> {
        upkeep::delete(&auth.transaction(), username).await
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

    /// Whether the held account still awaits its activation with a registration window
    /// ([`Account::registration_expires_at`]): its registration is still pending. Imported
    /// accounts have no window and never qualify.
    ///
    /// [`Account::registration_expires_at`]: super::Account::registration_expires_at
    pub(crate) fn registration_pending<S>(held: &Held<'_, S>) -> bool {
        let account = held.account();
        matches!(account.standing(), EmailStanding::AwaitingActivation)
            && account.registration_expires_at().is_some()
    }

    /// Whether the held account's registration window has ended without an activation: still
    /// pending ([`Self::registration_pending`]), and its window's end at or before the lock's
    /// time.
    pub(crate) fn window_passed<S>(held: &Held<'_, S>) -> bool {
        Self::registration_pending(held)
            && held
                .account()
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
    pub(crate) async fn remove_unactivated_in(held: &Held<'_, Token>) -> Result<bool> {
        rows::remove(&held.auth().transaction(), held.account().id()).await
    }
}
