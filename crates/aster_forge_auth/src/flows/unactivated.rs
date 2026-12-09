//! Removing accounts that never activated, with the holds of names tried with a taken address:
//! [`AccountFlows::delete_unactivated`] (47, 2026-12-09).

use std::num::NonZeroU32;

use aster_forge_db::retry::RetryConfig;
use aster_forge_db::transaction::{Attempt, with_transaction_retry};
use aster_forge_db::{DatabaseErrorKind, DbError};

use super::error::FlowError;
use super::hooks::AccountHooks;
use super::{AccountFlows, Inner};
use crate::account::stage::{Cooldown, NoAccount, Open, Token};
use crate::accounts::{AccountStore, AccountStoreError};
use crate::{AccountId, AuthConnection, AuthTxn};

/// At most this many passes of `limit` expired holds a run deletes: every hold expired by the
/// run's time, unless registrations outpace the upkeep by that much.
const HOLD_PASSES: u32 = 64;

/// What [`AccountFlows::delete_unactivated`] removed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Removed {
    /// Username holds that had expired, and the placeholders registrations leave.
    pub holds: u64,
    /// Accounts that never activated within their registration window.
    pub accounts: u64,
    /// Accounts the product's hook kept (something was granted to them).
    pub kept: u64,
}

/// How the removal of one account ended, committed.
enum Outcome {
    Removed,
    /// Another transaction holds it, or it activated meanwhile: left for a later run.
    Skipped,
}

/// Why one account's removal transaction rolls back.
#[derive(Debug)]
enum Abort<E> {
    /// The product's hook keeps the account: nothing of the transaction commits, what the hook
    /// wrote included.
    Kept,
    /// The row was gone under the lock: nothing commits.
    Gone,
    /// The database refused the account row's delete with an integrity error (a key into the
    /// account table the product left, a product trigger that refuses it): the database keeps
    /// this one account, and nothing commits.
    Refused(FlowError<E>),
    Failed(FlowError<E>),
}

impl<E> From<DbError> for Abort<E> {
    fn from(error: DbError) -> Self {
        Self::Failed(FlowError::Database(error))
    }
}

impl<E> From<FlowError<E>> for Abort<E> {
    fn from(error: FlowError<E>) -> Self {
        Self::Failed(error)
    }
}

impl<E> std::fmt::Display for Abort<E> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Kept => "the product keeps the account",
            Self::Gone => "the account row is gone",
            Self::Refused(_) => "the database refused the account row's delete",
            Self::Failed(_) => "the removal failed",
        })
    }
}

impl<H: AccountHooks> AccountFlows<H> {
    /// Removes what a registration leaves when it is never activated, at the end of its
    /// registration window (the account store's
    /// [`RegistrationWindow`](crate::accounts::RegistrationWindow) from its creation): every
    /// expired username hold (`AccountStore::delete_expired_holds`, pass after pass, 64 at most), then
    /// up to `limit` accounts still awaiting activation whose window has ended. Both in the same
    /// run, judged at one time, so a name tried with a taken address and one registered with a
    /// free address become free together. Run it periodically, as the products' one registration upkeep. Imported
    /// accounts have no window and are never removed this way.
    ///
    /// An account never activated has never signed in (it cannot), so it has no session and no
    /// second factor. The candidates are read in id order, page after page, until `limit` are
    /// removed or none is left, so accounts kept or skipped never stall the run. Each is removed
    /// in its own transaction: locked unless another transaction holds it (`SKIP LOCKED`: an
    /// activation, a resend or an administrator wins, and the account is left for the next run;
    /// a prober asking for its activation mail at that moment delays it by one run), judged
    /// again under the lock (still awaiting activation, its window ended), then the product
    /// removes its rows ([`AccountHooks::remove_unactivated_in`], which may keep the account:
    /// the transaction then rolls back), then Forge deletes its allowance slots and its links,
    /// and last the account row itself, for good: its username and address are free again. An
    /// account whose removal fails in the product's hook, or whose row's delete the database
    /// refuses with an integrity error (a key into the account table the product left, or a
    /// product trigger that raises one: `SQLite` reports a `RESTRICT` key as a trigger error), is
    /// skipped with a WARN, and the run goes on: either way that one account is kept. Any other
    /// failure ends the run (a trigger that raises another class, `PostgreSQL`'s plain
    /// `RAISE EXCEPTION`, `P0001`, included).
    ///
    /// # Errors
    ///
    /// Any other store's, database or clock error, which ends the run; what was removed before it
    /// stays removed.
    pub async fn delete_unactivated(
        &self,
        limit: NonZeroU32,
    ) -> Result<Removed, FlowError<H::Error>> {
        let inner = &self.inner;
        let mut removed = Removed::default();
        // One reading for the holds and the accounts, so both are judged at the same time.
        let now = inner.accounts.removal_time()?;
        for _ in 0..HOLD_PASSES {
            let deleted = inner.accounts.delete_holds_expired_by(now, limit).await?;
            removed.holds += deleted;
            if deleted < u64::from(limit.get()) {
                break;
            }
        }
        let mut after = None;
        'pages: while removed.accounts < u64::from(limit.get()) {
            let candidates = inner
                .accounts
                .unactivated_candidates(now, after, u64::from(limit.get()))
                .await?;
            aster_forge_db::pause_point!("unactivated.selected");
            let Some(&last) = candidates.last() else {
                break;
            };
            after = Some(last);
            for id in candidates {
                match inner.remove_one(id).await {
                    Ok(Outcome::Removed) => removed.accounts += 1,
                    Ok(Outcome::Skipped) | Err(Abort::Gone) => {}
                    Err(Abort::Kept) => removed.kept += 1,
                    Err(Abort::Refused(error) | Abort::Failed(error @ FlowError::Hook(_))) => {
                        skipped(id, &error);
                    }
                    Err(Abort::Failed(error)) => return Err(error),
                }
                if removed.accounts == u64::from(limit.get()) {
                    break 'pages;
                }
            }
        }
        aster_forge_logging::debug!(
            holds = removed.holds,
            accounts = removed.accounts,
            kept = removed.kept,
            "unactivated registrations removed"
        );
        Ok(removed)
    }
}

/// Whether the account row's delete failed on an integrity constraint: the database refusing the
/// removal of that one row (a `RESTRICT` or `NO ACTION` key into the account table the product
/// left, a product trigger that raises an integrity error on its delete; `SQLite` reports a
/// `RESTRICT` key as a trigger error, which the code classifies alike). That keeps the account,
/// as the product's hook may; it is not a fault, so the run goes on. Every other class (the
/// connection, a lock, a timeout) ends the run.
fn refused(error: &AccountStoreError) -> bool {
    matches!(
        error,
        AccountStoreError::Database(error)
            if error
                .database_error_kind()
                .is_some_and(DatabaseErrorKind::is_integrity_constraint)
    )
}

/// Logs an account whose removal failed and was skipped.
fn skipped<E: std::error::Error + 'static>(id: AccountId, error: &FlowError<E>) {
    aster_forge_logging::warn!(
        account = id.get(),
        error = error as &dyn std::error::Error,
        "the removal of an account that never activated failed: skipped"
    );
}

impl<H: AccountHooks> Inner<H> {
    /// Removes the account `id` in its own transaction, retried on a deadlock.
    async fn remove_one(&self, id: AccountId) -> Result<Outcome, Abort<H::Error>> {
        with_transaction_retry(
            &AuthConnection::new(self.db()),
            &RetryConfig::deadlock(),
            |Attempt { txn, .. }| Box::pin(self.remove_in(txn, id)),
            |abort: &Abort<H::Error>| match abort {
                Abort::Failed(error) => error.is_retryable(|hook| self.hooks.is_retryable(hook)),
                Abort::Kept | Abort::Gone | Abort::Refused(_) => false,
            },
        )
        .await
    }

    async fn remove_in(
        &self,
        auth: AuthTxn<'_, Open, NoAccount>,
        id: AccountId,
    ) -> Result<Outcome, Abort<H::Error>> {
        let Some(held) = self
            .accounts
            .lock_unless_held(auth, id)
            .await
            .map_err(FlowError::Accounts)?
        else {
            return Ok(Outcome::Skipped);
        };
        aster_forge_db::pause_point!("unactivated.locked");
        if !AccountStore::window_passed(&held) {
            return Ok(Outcome::Skipped);
        }
        let account = held.account().clone();
        if !self
            .hooks
            .remove_unactivated_in(held.auth(), &account)
            .await
            .map_err(FlowError::Hook)?
        {
            return Err(Abort::Kept);
        }
        let cooling = held.advance::<Cooldown>();
        self.cooldowns
            .delete_account_in(cooling.auth())
            .await
            .map_err(FlowError::Cooldowns)?;
        let token = cooling.advance::<Token>();
        self.tokens
            .delete_account_in(token.auth())
            .await
            .map_err(FlowError::Tokens)?;
        match AccountStore::remove_unactivated_in(token).await {
            Ok(true) => Ok(Outcome::Removed),
            Ok(false) => Err(Abort::Gone),
            Err(error) if refused(&error) => Err(Abort::Refused(FlowError::Accounts(error))),
            Err(error) => Err(Abort::Failed(FlowError::Accounts(error))),
        }
    }
}
