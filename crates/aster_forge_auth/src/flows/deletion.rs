//! Deleting an account, step 1 of the two-step deletion (design §2.9), and the release of a
//! deleted account's name: [`AccountFlows::delete_account_in`],
//! [`AccountFlows::release_deleted_name_in`].

use std::future::Future;

use aster_forge_mail::MailOutboxWake;

use super::AccountFlows;
use super::error::FlowError;
use super::execute::Executed;
use super::hooks::{AccountHooks, AdminRequest};
use crate::accounts::lifecycle::{
    self, Decision, DeletedName, Effects, Event, Live, NameAfterDeletion, Need, Reason, State,
    Transition,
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
    /// The product's [`AccountHooks::may_administer_in`] declined (`AdminRequest::Delete`):
    /// audited ([`AccountEvent::AdministrationRefused`]), nothing else written.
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
    /// The product's [`AccountHooks::may_administer_in`] declined (`AdminRequest::ReleaseName`):
    /// audited, nothing else written.
    Refused,
}

impl<H: AccountHooks> AccountFlows<H> {
    /// Deletes the account `held` locks (`AccountStore::lock_for_admin`), step 1 of the two-step
    /// deletion (design §2.9), in the product's transaction, which the product commits. The
    /// product's [`AccountHooks::may_administer_in`] decides first ([`AdminRequest::Delete`]),
    /// under the locks (a refusal is only audited). Then in the lock order: the account's sessions
    /// and pending sign-ins, its second factors, its allowance slots, its links and codes, the
    /// product's credentials ([`AccountHooks::remove_credentials_in`]) and the product's own step 1
    /// ([`AccountHooks::account_deleted_in`]: public access closed), the account purge queued in
    /// the product's task queue ([`AccountPurge`](super::AccountPurge)), then the row marked
    /// deleted (what signs in or reaches it cleared, the status disabled), keeping or releasing
    /// the name, and the audit ([`AccountEvent::Administered`] with [`AdminAction::Delete`],
    /// naming the account as it was before). No mail. Any error rolls all of it back, so the purge
    /// commits with the deletion or neither does; wake the queue after the commit. The row stays
    /// for the keys that point at it; the purge then removes the content in batches, each under
    /// `AccountStore::lock_deleted`, through [`AccountHooks::purge_deleted_in`].
    ///
    /// # Errors
    ///
    /// A store's or a hook's error; return it from the transaction so it rolls back.
    #[expect(
        clippy::manual_async_fn,
        reason = "an `async fn` keeps each argument twice in its future; measured in tests/flows/stack.rs"
    )]
    pub fn delete_account_in<'f>(
        &'f self,
        held: AdminHeld<'f>,
        name: NameAfterDeletion,
        context: &'f H::Context,
    ) -> impl Future<Output = Result<AccountDeletion, FlowError<H::Error>>> + Send + 'f {
        // A plain `fn` around an `async move` block: an `async fn` keeps each argument twice.
        async move {
            let inner = &self.inner;
            // A deletion queues no mail; the executor's wake is never armed here.
            let mut wake = MailOutboxWake::new(inner.mail_wakeup.clone());
            // Decided in a block that yields the executor's future: the lock and the decision
            // are gone from this future before its await.
            let (refused, run) = {
                let (held, actor) = held.into_parts();
                let state = State::Live(Live::of(held.account(), held.locked_at()));
                let mut event = Event::Delete {
                    name,
                    allowed: None,
                };
                let decision = loop {
                    match lifecycle::next(state, &mut event) {
                        Decision::Need(Need::MayDelete(ask)) => {
                            ask.answer(
                                inner
                                    .hooks
                                    .may_administer_in(
                                        held.auth().transaction(),
                                        actor,
                                        AdminRequest::Delete {
                                            target: held.account(),
                                        },
                                    )
                                    .await
                                    .map_err(FlowError::Hook)?,
                            );
                        }
                        decision @ (Decision::Next(_)
                        | Decision::Refused(_)
                        | Decision::Need(_)) => {
                            break decision;
                        }
                    }
                };
                let transition = match decision {
                    Decision::Next(transition) => transition,
                    Decision::Refused(refusal) => Transition {
                        state,
                        effects: Effects {
                            audits: refusal.audits,
                            ..Effects::default()
                        },
                    },
                    Decision::Need(_) => return Err(FlowError::LifecycleMismatch),
                };
                let refused = transition.effects.audits_only();
                (
                    refused,
                    inner.execute_in(held, actor.account(), transition, Some(context), &mut wake),
                )
            };
            match run.await? {
                Executed::Deleted(deleted) => Ok(AccountDeletion::Deleted(deleted)),
                Executed::Kept { .. } if refused => Ok(AccountDeletion::Refused),
                Executed::Kept { .. } | Executed::Removed | Executed::Gone | Executed::LinkGone => {
                    Err(FlowError::LifecycleMismatch)
                }
            }
        }
    }

    /// Releases the name of the deleted account `held` locks
    /// (`AccountStore::lock_deleted_for_admin`): from the commit on, its old name may be registered
    /// again, by a new account with a new id. The product's [`AccountHooks::may_administer_in`]
    /// decides first ([`AdminRequest::ReleaseName`]), under the locks (a refusal is only audited);
    /// the release is audited ([`AccountEvent::Administered`] with [`AdminAction::ReleaseName`]).
    ///
    /// # Errors
    ///
    /// A store's or a hook's error; return it from the transaction so it rolls back.
    #[expect(
        clippy::manual_async_fn,
        reason = "an `async fn` keeps each argument twice in its future; measured in tests/flows/stack.rs"
    )]
    pub fn release_deleted_name_in<'f>(
        &'f self,
        mut held: DeletedAdminHeld<'f>,
        context: &'f H::Context,
    ) -> impl Future<Output = Result<NameRelease, FlowError<H::Error>>> + Send + 'f {
        // A plain `fn` around an `async move` block: an `async fn` keeps each argument twice.
        async move {
            let inner = &self.inner;
            // Decided in a block that yields the executor's future, as for a deletion.
            let (release, run) = {
                let state = State::Deleted(if held.target().name_released() {
                    DeletedName::Released
                } else {
                    DeletedName::Reserved
                });
                let mut event = Event::ReleaseName { allowed: None };
                let decision = loop {
                    match lifecycle::next(state, &mut event) {
                        Decision::Need(Need::MayReleaseName(ask)) => {
                            ask.answer(
                                inner
                                    .hooks
                                    .may_administer_in(
                                        held.auth().transaction(),
                                        held.actor(),
                                        AdminRequest::ReleaseName {
                                            target: held.target(),
                                        },
                                    )
                                    .await
                                    .map_err(FlowError::Hook)?,
                            );
                        }
                        decision @ (Decision::Next(_)
                        | Decision::Refused(_)
                        | Decision::Need(_)) => {
                            break decision;
                        }
                    }
                };
                let (transition, release) = match decision {
                    Decision::Next(transition) => (transition, NameRelease::Released),
                    Decision::Refused(refusal) => {
                        let release = match refusal.reason {
                            Reason::AlreadyReleased => NameRelease::AlreadyReleased,
                            Reason::ProductRefused => NameRelease::Refused,
                            Reason::ConflictingChanges
                            | Reason::LinkNotValid
                            | Reason::NotEligible
                            | Reason::PasswordSignInOff
                            | Reason::NothingToDo
                            | Reason::NothingToMail
                            | Reason::UsernameTaken
                            | Reason::EmailTaken
                            | Reason::AwaitsActivation
                            | Reason::NotForThisAccount
                            | Reason::Skipped
                            | Reason::Kept
                            | Reason::NoAccount
                            | Reason::AccountExists
                            | Reason::MayNotSignIn
                            | Reason::AccessReviewInProgress => {
                                return Err(FlowError::LifecycleMismatch);
                            }
                        };
                        let transition = Transition {
                            state,
                            effects: Effects {
                                audits: refusal.audits,
                                ..Effects::default()
                            },
                        };
                        (transition, release)
                    }
                    Decision::Need(_) => return Err(FlowError::LifecycleMismatch),
                };
                (
                    release,
                    inner.execute_deleted_in(&mut held, transition, context),
                )
            };
            run.await?;
            Ok(release)
        }
    }
}
