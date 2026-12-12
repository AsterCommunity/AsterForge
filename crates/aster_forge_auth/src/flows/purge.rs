//! The account purge (#706): the task a deletion queues ([`AccountPurge`]), which removes the
//! deleted account's content through the product's [`AccountHooks::purge_deleted_in`], in batches,
//! each under the deleted account's lock.

use std::num::NonZeroU32;

use aster_forge_db::DbError;
use aster_forge_db::transaction::with_transaction_effects;
use aster_forge_tasks::{
    NewTask, TaskContext, TaskFailure, TaskHandler, TaskKind, TaskKindName, TaskLaneName,
    TaskRetryClass, TaskRun, TaskStop,
};
use serde::{Deserialize, Serialize};

use super::AccountFlows;
use super::hooks::AccountHooks;
use crate::accounts::{AccountStoreError, DeletedLock};
use crate::{AccountId, AuthConnection};

/// What one batch of a purge leaves ([`AccountHooks::purge_deleted_in`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum PurgeStep {
    /// More of the account's content is left: the next batch runs, in a new transaction.
    More,
    /// Nothing of the account's content is left: the purge is done.
    Done,
}

/// The task a deletion queues (`AccountFlows::delete_account_in`, in the deletion's transaction):
/// the purge of the deleted account's content, run batch by batch through the product's
/// [`AccountHooks::purge_deleted_in`], each batch in a transaction of its own that first locks the
/// deleted account (`AccountStore::lock_deleted`) and applies the batch's effects
/// ([`AccountHooks::purge_effects`]) by its outcome. A live account is never purged and an
/// unknown one has nothing left: either ends the task with no batch. The product registers it on
/// its consumers, on [`TaskLaneName::MAINTENANCE`] (`flows.account_purge()`).
///
/// The kind is `com.astercosm.forge.auth.account_purge`. A database or retryable product error
/// is tried again by itself, up to five attempts; any other error waits for an operator's retry.
pub struct AccountPurge<H: AccountHooks> {
    flows: AccountFlows<H>,
}

impl<H: AccountHooks> std::fmt::Debug for AccountPurge<H> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AccountPurge")
            .finish_non_exhaustive()
    }
}

/// What an [`AccountPurge`] task asks: the deleted account.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountPurgePayload {
    /// The deleted account's id.
    pub account_id: i64,
}

/// What a finished [`AccountPurge`] task did: how many batches ran (0 when the account was live
/// or unknown). The product logs what each batch removed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountPurged {
    /// The batches that ran.
    pub batches: u32,
}

/// Why a batch of an [`AccountPurge`] failed; the batch rolled back.
#[derive(Debug, thiserror::Error)]
pub enum AccountPurgeError<E> {
    /// Locking the deleted account failed.
    #[error("the account store failed")]
    Accounts(#[from] AccountStoreError),
    /// Beginning or committing the batch's transaction failed.
    #[error("the transaction failed")]
    Database(#[from] DbError),
    /// The product's purge failed.
    #[error("the product's purge failed")]
    Hook(#[source] E),
    /// The task was told to stop between batches (shutdown, a lost lease or a cancellation).
    #[error(transparent)]
    Stopped(#[from] TaskStop),
}

impl<H: AccountHooks> TaskKind for AccountPurge<H> {
    const KIND: TaskKindName = TaskKindName::new("com.astercosm.forge.auth.account_purge");
    type Payload = AccountPurgePayload;
    type Output = AccountPurged;
}

impl<H: AccountHooks> AccountPurge<H> {
    /// The purge of `account`, as a deletion queues it.
    pub(crate) fn task(account: AccountId) -> NewTask<Self> {
        NewTask::new(
            "Account purge",
            AccountPurgePayload {
                account_id: account.get(),
            },
        )
    }
}

impl<H: AccountHooks> TaskHandler for AccountPurge<H> {
    const LANE: TaskLaneName = TaskLaneName::MAINTENANCE;
    type Error = AccountPurgeError<H::Error>;

    async fn run(
        &self,
        task: TaskRun<'_, AccountPurgePayload>,
        ctx: &TaskContext,
    ) -> Result<AccountPurged, Self::Error> {
        let account = AccountId::new(task.payload().account_id);
        let inner = &self.flows.inner;
        let mut batches: u32 = 0;
        loop {
            ctx.ensure_active()?;
            let step = with_transaction_effects(
                &AuthConnection::new(inner.db()),
                inner.hooks.purge_effects(),
                async |auth, effects| -> Result<Option<PurgeStep>, Self::Error> {
                    Ok(match inner.accounts.lock_deleted(auth, account).await? {
                        DeletedLock::Held(held) => Some(
                            inner
                                .hooks
                                .purge_deleted_in(
                                    held.auth().transaction(),
                                    held.account(),
                                    effects,
                                )
                                .await
                                .map_err(AccountPurgeError::Hook)?,
                        ),
                        // A deleted account never comes back: a live one was never deleted
                        // (nothing to purge), and an unknown one has nothing left.
                        DeletedLock::Live | DeletedLock::Gone => None,
                    })
                },
            )
            .await?;
            match step {
                Some(PurgeStep::More) => batches = batches.saturating_add(1),
                Some(PurgeStep::Done) => {
                    batches = batches.saturating_add(1);
                    break;
                }
                None => break,
            }
        }
        aster_forge_logging::debug!(account = account.get(), batches, "deleted account purged");
        Ok(AccountPurged { batches })
    }

    fn failure(&self, error: &Self::Error) -> TaskFailure {
        let retryable = match error {
            AccountPurgeError::Accounts(error) => error.is_retryable(),
            AccountPurgeError::Database(error) => error.is_retryable(),
            AccountPurgeError::Hook(error) => self.flows.inner.hooks.is_retryable(error),
            AccountPurgeError::Stopped(_) => false,
        };
        let class = if retryable {
            TaskRetryClass::Auto
        } else {
            TaskRetryClass::Manual
        };
        TaskFailure::new(class, "account_purge", error)
    }

    fn max_attempts(&self) -> NonZeroU32 {
        NonZeroU32::new(5).unwrap_or(NonZeroU32::MIN)
    }
}

impl<H: AccountHooks> AccountFlows<H> {
    /// The handler of the account purge a deletion queues, for the product's consumers:
    /// `queue.consumers(..).lane(TaskLaneName::MAINTENANCE).handler(flows.account_purge())`.
    #[must_use]
    pub fn account_purge(&self) -> AccountPurge<H> {
        AccountPurge {
            flows: self.clone(),
        }
    }
}
