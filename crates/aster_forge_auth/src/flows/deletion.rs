//! Deleting an account, step 1 of the two-step deletion (design §2.9), and the release of a
//! deleted account's name: [`AccountFlows::delete_account_in`],
//! [`AccountFlows::release_deleted_name_in`].

use super::AccountFlows;
use super::error::FlowError;
use super::execute::Executed;
use super::hooks::AccountHooks;
use crate::accounts::lifecycle::{
    self, Decision, DeletedName, Effects, Event, Live, NameAfterDeletion, Need, Reason, State,
};
#[cfg(doc)]
use crate::accounts::lifecycle::{AccountEvent, AdminAction};
use crate::accounts::{AdminHeld, DeletedAccount, DeletedAdminHeld};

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
        context: &H::Context,
    ) -> Result<AccountDeletion, FlowError<H::Error>> {
        let inner = &self.inner;
        let (held, actor) = held.into_parts();
        let state = State::Live(Live::of(held.account(), held.locked_at()));
        let mut allowed = None;
        let decision = loop {
            match lifecycle::next(state, &Event::Delete { name, allowed }) {
                Decision::Need(Need::MayDelete) => {
                    allowed = Some(
                        inner
                            .hooks
                            .may_delete_in(held.auth(), actor, held.account())
                            .await
                            .map_err(FlowError::Hook)?,
                    );
                }
                decision => break decision,
            }
        };
        let effects = match decision {
            Decision::Next(transition) => transition.effects,
            Decision::Refused(refusal) => Effects {
                audits: refusal.audits,
                ..Effects::default()
            },
            Decision::Need(_) => return Err(FlowError::LifecycleMismatch),
        };
        match inner
            .execute_in(held, actor, &effects, Some(context))
            .await?
        {
            Executed::Deleted(deleted) => Ok(AccountDeletion::Deleted(deleted)),
            Executed::Kept { .. } if effects.audits_only() => Ok(AccountDeletion::Refused),
            Executed::Kept { .. } | Executed::Removed(_) => Err(FlowError::LifecycleMismatch),
        }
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
        let state = State::Deleted(if held.target().name_released() {
            DeletedName::Released
        } else {
            DeletedName::Reserved
        });
        let mut allowed = None;
        let decision = loop {
            match lifecycle::next(state, &Event::ReleaseName { allowed }) {
                Decision::Need(Need::MayReleaseName) => {
                    allowed = Some(
                        inner
                            .hooks
                            .may_release_name_in(held.auth(), held.actor(), held.target())
                            .await
                            .map_err(FlowError::Hook)?,
                    );
                }
                decision => break decision,
            }
        };
        let (effects, release) = match decision {
            Decision::Next(transition) => (transition.effects, NameRelease::Released),
            Decision::Refused(refusal) => (
                Effects {
                    audits: refusal.audits,
                    ..Effects::default()
                },
                if refusal.reason == Reason::AlreadyReleased {
                    NameRelease::AlreadyReleased
                } else {
                    NameRelease::Refused
                },
            ),
            Decision::Need(_) => return Err(FlowError::LifecycleMismatch),
        };
        inner
            .execute_deleted_in(&mut held, &effects, context)
            .await?;
        Ok(release)
    }
}
