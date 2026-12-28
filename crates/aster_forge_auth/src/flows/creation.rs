//! An administrator, or the server's command line, creates an account:
//! [`AccountFlows::create_account_in`], the one way to create an account other than a
//! registration and the external sign-in.

use std::future::Future;

use aster_forge_mail::MailOutboxWake;

use super::AccountFlows;
use super::error::FlowError;
use super::execute::Executed;
#[cfg(doc)]
use super::hooks::AuditedAccount;
use super::hooks::{AccountHooks, AdminRequest};
use super::policy::PasswordSignIn;
use crate::AuthTxn;
use crate::accounts::lifecycle::{self, Decision, Event, Need, Reason, Standing, State, Write};
#[cfg(doc)]
use crate::accounts::lifecycle::{AccountEvent, AdminAction};
use crate::accounts::{Created, CreatedRow, NewAccount, NewRow, NewlyCreated};
use crate::sessions::{Actor, ActorLock, Recency};
use crate::stage::{NoAccount, Open};

impl<H: AccountHooks> AccountFlows<H> {
    /// Creates the account `new` describes in the product's transaction (`auth`, before any
    /// other statement but the product's own earlier locks), which the product commits: with
    /// `new.status`, its address assumed (an administrator can waive the proof of an address,
    /// not supply it), with `new.password`, a change of it due when `new.must_change_password`.
    ///
    /// 1. Refused while password sign-in is off, before anything, as
    ///    [`Self::register_in`] is: [`FlowError::Disabled`].
    /// 2. `by` is locked and its session judged under the lock, as
    ///    `AccountStore::lock_for_admin` judges it, with the `recency` the product asks for
    ///    (`Recent`, as for a temporary password: the creation sets a password the administrator
    ///    knows): an ended session, or one not as recent as asked, is [`Created::SignInAgain`].
    ///    [`Actor::Offline`] is the server's command line (the first administrator, a recovery),
    ///    which access to the server's database authorizes; it has no sign-in and ignores
    ///    `recency`.
    /// 3. The product's [`AccountHooks::may_administer_in`] decides, under the actor's lock
    ///    ([`AdminRequest::Create`]): who may create accounts is the product's rule (the
    ///    administrator's role, say). A refusal is [`Created::Refused`], audited
    ///    ([`AccountEvent::AdministrationRefused`] with [`AdminAction::Create`], naming
    ///    [`AuditedAccount::NotCreated`]); nothing else is written, the name not claimed. The
    ///    audit survives only if the product commits the transaction: commit, then answer the
    ///    refusal (`403`), as for an administrator's refused change.
    /// 4. The username is claimed and the account inserted, without a read first:
    ///    [`Created::UsernameTaken`], [`Created::EmailTaken`].
    /// 5. The creation is audited ([`AccountEvent::Administered`] with [`AdminAction::Create`],
    ///    `FlowAudit::actor` the acting account, `None` for the command line).
    ///
    /// Write the product's own rows of
    /// the new account (its profile, its role) with [`Created::Held`]'s witness, in the same
    /// transaction. One creation per transaction: after a taken name or address, end the
    /// transaction promptly.
    ///
    /// With [`Actor::Session`] the claim of the name, and the shared read of the account that has
    /// the name or the address (before the insert, and after a refused one), wait with the
    /// administrator's account locked: outside the lock order ("Waits outside the order" on
    /// [`AuthTxn`]). They can meet [`Self::delete_unactivated`] releasing the administrator's own
    /// expired name, or a transaction that locked the other account and waits for the
    /// administrator's (`AccountStore::lock_for_admin` over both); the database breaks the cycle,
    /// and the side it picks fails with a retryable error ([`FlowError::is_retryable`]): retry
    /// the creation.
    ///
    /// The store's creation is crate-private:
    ///
    /// ```compile_fail,E0624
    /// let _ = aster_forge_auth::accounts::AccountStore::create_row;
    /// ```
    ///
    /// # Errors
    ///
    /// [`FlowError::Disabled`] while password sign-in is off, before anything is written; a
    /// store's or a hook's error (the audit), which rolls the creation back: return it from the
    /// transaction.
    #[expect(
        clippy::manual_async_fn,
        reason = "an `async fn` keeps each argument twice in its future; measured in tests/flows/stack.rs"
    )]
    pub fn create_account_in<'f, 't: 'f>(
        &'f self,
        auth: AuthTxn<'t, Open, NoAccount>,
        by: &'f Actor<'f>,
        new: NewAccount<'f>,
        recency: Recency,
        context: &'f H::Context,
    ) -> impl Future<Output = Result<Created<'t>, FlowError<H::Error>>> + Send + 'f {
        // A plain `fn` around an `async move` block: an `async fn` keeps each argument twice.
        async move {
            let inner = &self.inner;
            if inner.policy().password_sign_in() == PasswordSignIn::Disabled {
                return Err(FlowError::Disabled);
            }
            // Creation queues no mail; the executor's wake is never armed here.
            let mut wake = MailOutboxWake::new(inner.mail_wakeup.clone());
            // Decided and inserted in a block that yields the executor's future: the decision
            // and the insert are gone from this future before its await.
            let rest = {
                let actor = match inner.accounts.lock_actor_in(&auth, by, recency).await? {
                    ActorLock::Locked(actor) => actor,
                    ActorLock::SignInAgain => return Ok(Created::SignInAgain),
                };
                let mut event = Event::Create {
                    new: &new,
                    allowed: None,
                };
                let decision = loop {
                    let decision = lifecycle::next(State::Absent, &mut event);
                    let Decision::Need(Need::MayCreate(ask)) = decision else {
                        break decision;
                    };
                    ask.answer(
                        inner
                            .hooks
                            .may_administer_in(
                                auth.transaction(),
                                actor,
                                AdminRequest::Create { new: &new },
                            )
                            .await
                            .map_err(FlowError::Hook)?,
                    );
                };
                let mut transition = match decision {
                    Decision::Next(transition) => transition,
                    Decision::Refused(refusal) if refusal.reason == Reason::ProductRefused => {
                        inner
                            .audit_refused_creation_in(&auth, &new, actor, &refusal, context)
                            .await?;
                        return Ok(Created::Refused);
                    }
                    Decision::Refused(_) | Decision::Need(_) => {
                        return Err(FlowError::LifecycleMismatch);
                    }
                };
                // The creation's one write is the insert, which gives the lock the executor
                // writes the rest under: the row as `next` decided it.
                let &[
                    Write::Create {
                        standing: Standing::Assumed,
                        must_change_password,
                        status,
                    },
                ] = transition.effects.writes.as_slice()
                else {
                    return Err(FlowError::LifecycleMismatch);
                };
                transition.effects.writes.clear();
                let row = NewRow {
                    must_change_password,
                    status,
                    ..NewRow::from(new)
                };
                let created = match inner.accounts.create_row(auth, row).await? {
                    CreatedRow::Held(created) => created,
                    CreatedRow::UsernameTaken(_) => return Ok(Created::UsernameTaken),
                    CreatedRow::EmailTaken { taken, .. } => return Ok(Created::EmailTaken(taken)),
                };
                inner.execute_in(
                    created.into_held(),
                    actor.account(),
                    transition,
                    Some(context),
                    &mut wake,
                )
            };
            match rest.await? {
                Executed::Kept {
                    held,
                    mailed: false,
                } => Ok(Created::Held(NewlyCreated::new(held))),
                Executed::Kept { mailed: true, .. }
                | Executed::Deleted(_)
                | Executed::Removed
                | Executed::Gone
                | Executed::LinkGone => Err(FlowError::LifecycleMismatch),
            }
        }
    }
}
