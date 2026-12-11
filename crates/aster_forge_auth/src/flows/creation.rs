//! An administrator, or the server's command line, creates an account:
//! [`AccountFlows::create_account_in`], the one way to create an account other than a
//! registration and the external sign-in.

use std::future::Future;

use super::AccountFlows;
use super::error::FlowError;
use super::execute::Executed;
use super::hooks::AccountHooks;
use super::policy::PasswordSignIn;
use crate::AuthTxn;
use crate::accounts::lifecycle::{self, Decision, Event, State, Write};
#[cfg(doc)]
use crate::accounts::lifecycle::{AccountEvent, AdminAction};
use crate::accounts::{Created, CreatedRow, NewAccount, NewRow, NewlyCreated};
use crate::sessions::{Actor, ActorLock};
use crate::stage::{NoAccount, Open};

impl<H: AccountHooks> AccountFlows<H> {
    /// Creates the account `new` describes in the product's transaction (`auth`, before any
    /// other statement but the product's own earlier locks), which the product commits: active,
    /// its address assumed (an administrator can waive the proof of an address, not supply it),
    /// with `new.password`, a change of it due when `new.must_change_password`.
    ///
    /// 1. Refused while password sign-in is off, before anything, as
    ///    [`Self::register_in`] is: [`FlowError::Disabled`].
    /// 2. `by` is locked and its session judged under the lock, as
    ///    `AccountStore::lock_for_admin` judges it (any live session): an ended one is
    ///    [`Created::SignInAgain`]. [`Actor::Offline`] is the server's command line (the first
    ///    administrator, a recovery), which access to the server's database authorizes.
    /// 3. The username is claimed and the account inserted, without a read first:
    ///    [`Created::UsernameTaken`], [`Created::EmailTaken`].
    /// 4. The creation is audited ([`AccountEvent::Administered`] with [`AdminAction::Create`],
    ///    `FlowAudit::actor` the acting account, `None` for the command line).
    ///
    /// Who may create accounts is the product's rule, checked by its route before it calls this
    /// (the administrator's role, say); there is no hook for it. Write the product's own rows of
    /// the new account (its profile, its role) with [`Created::Held`]'s witness, in the same
    /// transaction. One creation per transaction: after a taken name or address, end the
    /// transaction promptly.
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
        context: &'f H::Context,
    ) -> impl Future<Output = Result<Created<'t>, FlowError<H::Error>>> + Send + 'f {
        // A plain `fn` around an `async move` block: an `async fn` keeps each argument twice.
        async move {
            let inner = &self.inner;
            if inner.policy().password_sign_in() == PasswordSignIn::Disabled {
                return Err(FlowError::Disabled);
            }
            // Decided and inserted in a block that yields the executor's future: the decision
            // and the insert are gone from this future before its await.
            let rest = {
                let actor = match inner.accounts.lock_actor_in(&auth, by).await? {
                    ActorLock::Locked(actor) => actor,
                    ActorLock::SignInAgain => return Ok(Created::SignInAgain),
                };
                let mut event = Event::Create(&new);
                let Decision::Next(mut transition) = lifecycle::next(State::Absent, &mut event)
                else {
                    return Err(FlowError::LifecycleMismatch);
                };
                // The creation's one write is the insert, which gives the lock the executor
                // writes the rest under.
                if transition.effects.writes != [Write::Create(&new)] {
                    return Err(FlowError::LifecycleMismatch);
                }
                transition.effects.writes.clear();
                let created = match inner.accounts.create_row(auth, NewRow::from(new)).await? {
                    CreatedRow::Held(created) => created,
                    CreatedRow::UsernameTaken(_) => return Ok(Created::UsernameTaken),
                    CreatedRow::EmailTaken { taken, .. } => return Ok(Created::EmailTaken(taken)),
                };
                inner.execute_in(created.into_held(), actor, transition, Some(context))
            };
            match rest.await? {
                Executed::Kept {
                    held,
                    mailed: false,
                } => Ok(Created::Held(NewlyCreated::new(held))),
                Executed::Kept { mailed: true, .. }
                | Executed::Deleted(_)
                | Executed::Removed
                | Executed::Gone => Err(FlowError::LifecycleMismatch),
            }
        }
    }
}
