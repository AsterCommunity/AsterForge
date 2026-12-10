//! Deleting an account, step 1 of the two-step deletion (design §2.9), and the release of a
//! deleted account's name: [`AccountFlows::delete_account_in`],
//! [`AccountFlows::release_deleted_name_in`].

use super::admin::AdminAction;
use super::error::FlowError;
use super::hooks::{AccountEvent, AccountHooks, AuditedAccount};
use super::steps::{AdminSteps, StepEvent};
use super::{AccountFlows, Inner};
use crate::accounts::{AdminHeld, DeletedAccount, DeletedAdminHeld};
use crate::stage::{Cooldown, Flow, Identity, Mfa, Token};

/// With [`AccountFlows::delete_account_in`]: what happens to the deleted account's name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NameAfterDeletion {
    /// Kept by the deleted account: nobody registers it again, so history keeps naming one
    /// account. Released later with [`AccountFlows::release_deleted_name_in`].
    Reserve,
    /// Free from the commit on: the deleted account is named `~<id>`, which no username policy
    /// parses.
    Release,
}

/// What [`AccountFlows::delete_account_in`] did.
#[derive(Debug)]
#[must_use]
pub enum AccountDeletion {
    /// The account is deleted in this transaction: what is left of it. No lock of a live
    /// account is handed back, so nothing after it reads a live-looking account.
    Deleted(DeletedAccount),
    /// The product's [`AccountHooks::may_delete_in`] declined: audited
    /// ([`AccountEvent::AdministrationRefused`]), nothing else written.
    Refused,
}

/// What [`AccountFlows::release_deleted_name_in`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum NameRelease {
    /// The name is free from the commit on; audited.
    Released,
    /// It was released before: nothing written.
    AlreadyReleased,
    /// The product's [`AccountHooks::may_release_name_in`] declined: audited, nothing else
    /// written.
    Refused,
}

impl<H: AccountHooks> AccountFlows<H> {
    /// Deletes the account `held` locks (`AccountStore::lock_for_admin`), step 1 of the two-step
    /// deletion (design §2.9), in the product's transaction, which the product commits. The
    /// product's [`AccountHooks::may_delete_in`] decides first, under the locks (a refusal is only
    /// audited). Then in the lock order: the account's sessions and pending sign-ins, its second
    /// factors, its allowance slots, its links and codes, the product's credentials
    /// ([`AccountHooks::remove_credentials_in`]) and the product's own step 1
    /// ([`AccountHooks::account_deleted_in`]: public access closed, the purge task recorded),
    /// then the row marked deleted (what signs in or reaches it cleared, the status disabled),
    /// keeping or releasing the name, and the audit ([`AccountEvent::Administered`] with
    /// [`AdminAction::Delete`], naming the account as it was before). No mail. Any error rolls
    /// all of it back, so the purge task commits with the deletion or neither does. The row
    /// stays for the keys that point at it; the product's purge task then removes the content in
    /// batches, each under `AccountStore::lock_deleted`, and deletes its profile row last.
    ///
    /// # Errors
    ///
    /// A store's or a hook's error; return it from the transaction so it rolls back.
    pub async fn delete_account_in(
        &self,
        held: AdminHeld<'_>,
        name: NameAfterDeletion,
        steps: &impl AdminSteps<H>,
        context: &H::Context,
    ) -> Result<AccountDeletion, FlowError<H::Error>> {
        let inner = &self.inner;
        if !inner
            .hooks
            .may_delete_in(held.auth(), held.actor(), held.target())
            .await
            .map_err(FlowError::Hook)?
        {
            inner
                .audit_admin_in(
                    held.auth(),
                    AccountEvent::AdministrationRefused(AdminAction::Delete),
                    AuditedAccount::Live(held.target()),
                    held.actor(),
                    context,
                )
                .await?;
            return Ok(AccountDeletion::Refused);
        }
        inner.delete_in(held, name, steps, context).await
    }

    /// Releases the name of the deleted account `held` locks
    /// (`AccountStore::lock_deleted_for_admin`): from the commit on, its old name may be
    /// registered again, by a new account with a new id. The product's
    /// [`AccountHooks::may_release_name_in`] decides first, under the locks (a refusal is only
    /// audited); the release is audited ([`AccountEvent::Administered`] with
    /// [`AdminAction::ReleaseName`]).
    ///
    /// # Errors
    ///
    /// A store's or a hook's error; return it from the transaction so it rolls back.
    pub async fn release_deleted_name_in(
        &self,
        mut held: DeletedAdminHeld<'_>,
        context: &H::Context,
    ) -> Result<NameRelease, FlowError<H::Error>> {
        let inner = &self.inner;
        if !inner
            .hooks
            .may_release_name_in(held.auth(), held.actor(), held.target())
            .await
            .map_err(FlowError::Hook)?
        {
            inner
                .audit_admin_in(
                    held.auth(),
                    AccountEvent::AdministrationRefused(AdminAction::ReleaseName),
                    AuditedAccount::Deleted(held.target()),
                    held.actor(),
                    context,
                )
                .await?;
            return Ok(NameRelease::Refused);
        }
        if !inner.accounts.release_name_in(held.deleted_mut()).await? {
            return Ok(NameRelease::AlreadyReleased);
        }
        inner
            .audit_admin_in(
                held.auth(),
                AccountEvent::Administered(AdminAction::ReleaseName),
                AuditedAccount::Deleted(held.target()),
                held.actor(),
                context,
            )
            .await?;
        Ok(NameRelease::Released)
    }
}

impl<H: AccountHooks> Inner<H> {
    /// Step 1, after the product's decision, in the lock order.
    async fn delete_in<'t>(
        &self,
        held: AdminHeld<'t>,
        name: NameAfterDeletion,
        steps: &impl AdminSteps<H>,
        context: &H::Context,
    ) -> Result<AccountDeletion, FlowError<H::Error>> {
        self.accounts.delete_sessions_in(&held).await?;
        let flow: AdminHeld<'t, Flow> = held.advance();
        steps
            .at_flow(flow.auth(), flow.target(), StepEvent::Deleted)
            .await?;
        let mut mfa: AdminHeld<'t, Mfa> = flow.advance();
        self.remove_second_factors_in(&mut mfa).await?;
        let cooldown: AdminHeld<'t, Cooldown> = mfa.advance();
        self.cooldowns.delete_account_in(cooldown.auth()).await?;
        let token: AdminHeld<'t, Token> = cooldown.advance();
        self.tokens.delete_account_in(token.auth()).await?;
        let identity: AdminHeld<'t, Identity> = token.advance();
        self.hooks
            .remove_credentials_in(identity.auth(), identity.target())
            .await
            .map_err(FlowError::Hook)?;
        self.hooks
            .account_deleted_in(identity.auth(), identity.target())
            .await
            .map_err(FlowError::Hook)?;
        // The audit names the account as it was: who was deleted.
        self.audit_admin_in(
            identity.auth(),
            AccountEvent::Administered(AdminAction::Delete),
            AuditedAccount::Live(identity.target()),
            identity.actor(),
            context,
        )
        .await?;
        let deleted = self
            .accounts
            .mark_deleted_in(identity, name == NameAfterDeletion::Release)
            .await?;
        Ok(AccountDeletion::Deleted(deleted))
    }
}
