//! The account purge (#706): the task a deletion queues ([`AccountPurge`]), which removes the
//! deleted account's content through the product's [`AccountHooks::purge_deleted_in`], in batches,
//! each under the deleted account's lock, and the reconcile that queues it again until it
//! finished.

use std::num::NonZeroU32;

use aster_forge_db::DbError;
use aster_forge_db::transaction::{with_transaction, with_transaction_effects};
use aster_forge_tasks::{
    EnsuredTask, NewTask, TaskContext, TaskFailure, TaskHandler, TaskKind, TaskKindName,
    TaskLaneName, TaskRetryClass, TaskRun, TaskStop,
};
use serde::{Deserialize, Serialize};

use super::AccountFlows;
use super::error::FlowError;
use super::hooks::AccountHooks;
use crate::accounts::{AccountStoreError, DeletedLock};
use crate::{AccountId, AuthConnection};

/// The attempts an automatic failure of a purge counts before it is final.
const MAX_ATTEMPTS: NonZeroU32 = match NonZeroU32::new(5) {
    Some(attempts) => attempts,
    None => NonZeroU32::MIN,
};

/// The deleted accounts one reconcile looks at, at most.
const RECONCILE_BATCH: u64 = 64;

/// What one batch of a purge leaves ([`AccountHooks::purge_deleted_in`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum PurgeStep {
    /// More of the account's content is left: the next batch runs, in a new transaction. A batch
    /// that answers it must have deleted something, or the task never ends.
    More,
    /// Nothing of the account's content is left: the purge is done, and recorded as done in the
    /// same transaction.
    Done,
}

/// The task a deletion queues (`AccountFlows::delete_account_in`, in the deletion's transaction):
/// the purge of the deleted account's content, run batch by batch through the product's
/// [`AccountHooks::purge_deleted_in`], each batch in a transaction of its own that first locks the
/// deleted account and applies the batch's effects ([`AccountHooks::purge_effects`]) by its
/// outcome. The batch that answers [`PurgeStep::Done`] also records that the purge finished
/// (the account row's `purged_at`), in its transaction: the content's last removal and the
/// record commit together. A live account is never purged and an unknown one has nothing left:
/// either ends the task with no batch. The product registers it on its consumers, on
/// [`TaskLaneName::MAINTENANCE`] (`flows.account_purge()`).
///
/// The kind is `com.astercosm.forge.auth.account_purge`; each task is named after its account
/// and targets it (`account:<id>`). A database or retryable product error is tried again by
/// itself, up to five attempts; any other error waits for an operator's retry. A purge never
/// stays undone: the account flows' upkeep queues it again on every pass while its account has
/// no `purged_at` and no live purge task (after a final failure, and after an operator's
/// cancellation, which only pauses it).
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

/// What a finished [`AccountPurge`] task did: how many batches its last attempt ran (0 when the
/// account was live or unknown; an attempt that failed is not counted). The product logs what
/// each batch removed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountPurged {
    /// The batches the last attempt ran.
    pub batches: u32,
}

/// Why a batch of an [`AccountPurge`] failed; the batch rolled back.
#[derive(Debug, thiserror::Error)]
pub enum AccountPurgeError<E> {
    /// Locking the deleted account, or recording the purge as done, failed.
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
    /// The purge of `account`, named after it and targeting it: a deletion queues it, and the
    /// reconcile ensures it (one live purge per account).
    pub(crate) fn task(account: AccountId) -> NewTask<Self> {
        NewTask::new(
            format!("Account purge #{}", account.get()),
            AccountPurgePayload {
                account_id: account.get(),
            },
        )
        .target(format!("account:{}", account.get()))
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
                    let DeletedLock::Held(held) =
                        inner.accounts.lock_deleted(auth, account).await?
                    else {
                        // A deleted account never comes back: a live one was never deleted
                        // (nothing to purge), and an unknown one has nothing left.
                        return Ok(None);
                    };
                    let step = inner
                        .hooks
                        .purge_deleted_in(held.auth().transaction(), held.account(), effects)
                        .await
                        .map_err(AccountPurgeError::Hook)?;
                    if step == PurgeStep::Done {
                        inner.accounts.mark_purged_in(&held).await?;
                    }
                    Ok(Some(step))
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
            // Not consulted: a stop is Forge's own decision (its lease guard), which ends the
            // attempt as a lost lease, a shutdown or a cancellation whatever this answers.
            AccountPurgeError::Stopped(_) => false,
        };
        let class = if retryable {
            TaskRetryClass::Auto
        } else {
            TaskRetryClass::Manual
        };
        TaskFailure::new(class, "account_purge", ErrorChain(error))
    }

    fn max_attempts(&self) -> NonZeroU32 {
        MAX_ATTEMPTS
    }
}

/// An error and every source under it, joined by `: `: the operator's text of a failed purge
/// carries the product's error, not only the variant's.
struct ErrorChain<'a>(&'a (dyn std::error::Error + 'static));

impl std::fmt::Display for ErrorChain<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.0)?;
        let mut source = self.0.source();
        while let Some(error) = source {
            write!(formatter, ": {error}")?;
            source = error.source();
        }
        Ok(())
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

    /// The upkeep's reconcile of the account purge: up to [`RECONCILE_BATCH`] deleted accounts
    /// whose purge has not finished, in id order after where the last pass stopped (from the
    /// first again once it reached the end), each given a live purge task: the queue's
    /// [`TaskQueue::ensure`](aster_forge_tasks::TaskQueue::ensure) keeps a live one, queues one
    /// after a cancellation or none, and a final failure is retried
    /// ([`TaskQueue::retry_in`](aster_forge_tasks::TaskQueue::retry_in)). Returns how many it
    /// queued.
    pub(super) async fn reconcile_purges(&self) -> Result<u64, FlowError<H::Error>> {
        let inner = &self.inner;
        let after = *inner
            .purge_cursor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let accounts = inner.accounts.unpurged(after, RECONCILE_BATCH).await?;
        let full = u64::try_from(accounts.len()).is_ok_and(|read| read == RECONCILE_BATCH);
        *inner
            .purge_cursor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            accounts.last().copied().filter(|_| full);
        let mut queued: u64 = 0;
        for account in accounts {
            match inner.tasks.ensure(AccountPurge::<H>::task(account)).await? {
                EnsuredTask::Enqueued(_) => queued = queued.saturating_add(1),
                EnsuredTask::PreviouslyFailed(failed) => {
                    let tasks = &inner.tasks;
                    let _retried = with_transaction(inner.db(), async |txn| {
                        tasks.retry_in(txn, failed.id()).await
                    })
                    .await?;
                    tasks.wake();
                    queued = queued.saturating_add(1);
                }
                // A purge carries no dedupe key, so only a live task holds its account.
                EnsuredTask::AlreadyActive(_) | EnsuredTask::DedupeKeyHeld(_) => {}
            }
        }
        if queued > 0 {
            aster_forge_logging::info!(queued, "account purges queued again");
        }
        Ok(queued)
    }
}
