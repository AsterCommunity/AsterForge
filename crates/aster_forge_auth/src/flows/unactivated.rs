//! Removing accounts that never activated, with the holds of names tried with a taken address:
//! [`AccountFlows::delete_unactivated`] (47, 2026-12-09).

use std::num::NonZeroU32;

use aster_forge_db::DatabaseErrorKind;
use aster_forge_db::retry::RetryConfig;
use aster_forge_db::transaction::{Attempt, with_transaction_retry};

use super::error::FlowError;
use super::hooks::AccountHooks;
use super::{AccountFlows, Inner};
use crate::account::stage::{Cooldown, NoAccount, Open, Token};
use crate::accounts::AccountStoreError;
use crate::{AccountId, AuthConnection, AuthTxn};

/// What [`AccountFlows::delete_unactivated`] removed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Removed {
    /// Username holds that had expired, and the placeholders registrations leave.
    pub holds: u64,
    /// Accounts that never activated within the registration window.
    pub accounts: u64,
    /// Accounts the product's hook kept (something was granted to them).
    pub kept: u64,
}

/// How the removal of one account ended.
enum Outcome {
    Removed,
    Kept,
    /// Another transaction holds it, or it activated meanwhile: left for a later run.
    Skipped,
}

impl<H: AccountHooks> AccountFlows<H> {
    /// Removes what a registration leaves when it is never activated, one registration window
    /// (the account store's [`RegistrationWindow`](crate::accounts::RegistrationWindow)) after
    /// it: the username holds that expired (`AccountStore::delete_expired_holds`), then up to
    /// `limit` accounts still awaiting activation whose window has passed. Both in the same run,
    /// so a name tried with a taken address and one registered with a free address become free
    /// together. Run it periodically, as the products' one registration upkeep.
    ///
    /// An account never activated has never signed in (it cannot), so it has no session and no
    /// second factor. Each is removed in its own transaction: locked unless another transaction
    /// holds it (`SKIP LOCKED`: an activation, a resend or an administrator wins, and the account
    /// is left for the next run), judged again under the lock (still awaiting activation, its
    /// window passed), then the product removes its rows ([`AccountHooks::remove_unactivated_in`],
    /// which may keep the account), then Forge deletes its allowance slots and its links, and
    /// last the account row itself, for good: its username and address are free again. A key into
    /// the account table the product left refuses the delete: that account is skipped with a
    /// WARN, and the run goes on.
    ///
    /// # Errors
    ///
    /// A store's or the hook's error; accounts removed before it stay removed.
    pub async fn delete_unactivated(
        &self,
        limit: NonZeroU32,
    ) -> Result<Removed, FlowError<H::Error>> {
        let inner = &self.inner;
        let mut removed = Removed {
            holds: inner.accounts.delete_expired_holds(limit).await?,
            ..Removed::default()
        };
        let candidates = inner
            .accounts
            .unactivated_candidates(u64::from(limit.get()))
            .await?;
        aster_forge_db::pause_point!("unactivated.selected");
        for id in candidates {
            match inner.remove_one(id).await {
                Ok(Outcome::Removed) => removed.accounts += 1,
                Ok(Outcome::Kept) => removed.kept += 1,
                Ok(Outcome::Skipped) => {}
                Err(FlowError::Accounts(AccountStoreError::Database(error)))
                    if error.database_error_kind()
                        == Some(DatabaseErrorKind::ForeignKeyConstraint) =>
                {
                    aster_forge_logging::warn!(
                        account = id.get(),
                        error = &error as &dyn std::error::Error,
                        "an account that never activated is still referenced: skipped"
                    );
                }
                Err(error) => return Err(error),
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

impl<H: AccountHooks> Inner<H> {
    /// Removes the account `id` in its own transaction, retried on a deadlock.
    async fn remove_one(&self, id: AccountId) -> Result<Outcome, FlowError<H::Error>> {
        with_transaction_retry(
            &AuthConnection::new(self.db()),
            &RetryConfig::deadlock(),
            |Attempt { txn, .. }| Box::pin(self.remove_in(txn, id)),
            |error: &FlowError<H::Error>| error.is_retryable(|hook| self.hooks.is_retryable(hook)),
        )
        .await
    }

    async fn remove_in(
        &self,
        auth: AuthTxn<'_, Open, NoAccount>,
        id: AccountId,
    ) -> Result<Outcome, FlowError<H::Error>> {
        let Some(held) = self.accounts.lock_unless_held(auth, id).await? else {
            return Ok(Outcome::Skipped);
        };
        aster_forge_db::pause_point!("unactivated.locked");
        if !self.accounts.window_passed(&held) {
            return Ok(Outcome::Skipped);
        }
        let account = held.account().clone();
        if !self
            .hooks
            .remove_unactivated_in(held.auth(), &account)
            .await
            .map_err(FlowError::Hook)?
        {
            return Ok(Outcome::Kept);
        }
        let cooling = held.advance::<Cooldown>();
        self.cooldowns.delete_account_in(cooling.auth()).await?;
        let token = cooling.advance::<Token>();
        self.tokens.delete_account_in(token.auth()).await?;
        self.accounts.remove_unactivated_in(token).await?;
        Ok(Outcome::Removed)
    }
}
