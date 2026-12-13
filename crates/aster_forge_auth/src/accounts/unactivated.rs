//! The account store's part of removing registrations that never activated (feature
//! `account-flows`): the expired holds in their order, the hold's lock and delete, the check a
//! delivery makes before it locks an account, and the account's removal.
//! `AccountFlows::delete_unactivated` runs them, with the product's hook in between.

use std::num::NonZeroU32;

use aster_forge_db::clock::WaitBound;
use chrono::{DateTime, Utc};

use super::error::{AccountStoreError, Result};
use super::held::Held;
use super::holds::upkeep::{self, ExpiredHold};
use super::lifecycle::Live;
use super::model::Account;
use super::rows;
use super::store::AccountStore;
use crate::stage::{NoAccount, Open};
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

    /// `account`'s state as read without a lock, its window judged by a clock reading without a
    /// lock: the checks before the account's lock (a delivery of a mail to an account past its
    /// window refuses it there, so asking for the mail never holds up the removal, which waits for
    /// the account's lock; a password login's admission refuses there before any hash). Judged
    /// again under the lock.
    pub(crate) fn live_unlocked(&self, account: &Account) -> Result<Live> {
        let now = self
            .clock()
            .now_unlocked(WaitBound::RowLocksOf(
                "a check before the account's lock: a delivery that would lock an account past \
                 its registration window, or a password login's admission",
            ))
            .map_err(AccountStoreError::Clock)?;
        Ok(Live::of(account, now))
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

    /// The first statements of a hold's release: locks the hold unless another transaction holds it
    /// (`SKIP LOCKED`), judges it under the lock (still as read, expired by the clock read after
    /// the lock), then finds the live account of its name, if any, by a plain read. The hold's lock
    /// comes before the account's, as in `create_row`, which claims the name before it inserts the
    /// account. The paths that claim a name while holding an account do it the other way round
    /// ("Waits outside the order" on [`AuthTxn`]): on that name the database breaks the cycle
    /// with a retryable deadlock (`AccountFlows::delete_unactivated`). `None` leaves the hold for
    /// a later run.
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
    pub(crate) async fn delete_hold_in<S, A: crate::stage::Holder>(
        auth: &AuthTxn<'_, S, A>,
        username: &str,
    ) -> Result<()> {
        upkeep::delete(&auth.transaction(), username).await
    }

    /// Deletes the held account's row for good, at the last stage, after the product's rows and
    /// Forge's own rows of it are gone: an account that never activated, judged under this lock
    /// (`Event::RemoveUnactivated`). Whether it deleted the row.
    ///
    /// A key into the account table that the product did not remove first refuses the delete
    /// (`RESTRICT`): [`AccountStoreError::Database`], a foreign-key violation; return it so the
    /// transaction rolls back.
    pub(crate) async fn remove_unactivated_in<S>(held: &Held<'_, S>) -> Result<bool> {
        rows::remove(&held.auth().transaction(), held.account().id()).await
    }
}
