//! The password reset by a mailed link: [`AccountFlows::preview_password_reset`] and
//! [`AccountFlows::confirm_password_reset`].

use aster_forge_db::DbError;
use aster_forge_db::transaction::{Attempt, with_transaction_retrying};

use super::error::FlowError;
use super::execute::Executed;
use super::hooks::{AccountHooks, MailFlow};
use super::policy::{FlowPolicy, PasswordSignIn, purpose};
use super::{AccountFlows, Inner};
use crate::accounts::lifecycle::{
    self, Decision, Effects, Event, Hook, Live, MailedLink, Need, ResetCredentials, State,
    Transition,
};
use crate::accounts::{Account, AccountLock};

use crate::credentials::{NewPasswordError, NewPasswordHash, PasswordRejected};
use crate::sign_in::FirstFactor;
use crate::stage::{NoAccount, Open};
use crate::verification::{FoundLink, LinkSecret};
use crate::{AuthConnection, AuthTxn};

/// What a password reset by a live link would do, for the reset page before the form
/// ([`AccountFlows::preview_password_reset`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum ResetPreview {
    /// The address is proven or assumed: passkeys, linked logins and app passwords stay.
    KeepsCredentials,
    /// The address is neither proven nor assumed: the reset removes what gives access without a
    /// sign-in (passkeys, linked logins, app or `WebDAV` passwords; second factors stay). The page
    /// says so before the new password is set.
    RemovesCredentials,
    /// "Link not valid": unknown, used, expired or superseded, or a reset the confirmation would
    /// refuse. One answer for all.
    LinkNotValid,
}

/// The answer to [`AccountFlows::confirm_password_reset`].
#[derive(Debug)]
#[must_use]
pub enum PasswordReset {
    /// The password is set; see [`ResetDone`].
    Reset(ResetDone),
    /// The verifier's password policy refused the new password: nothing was written.
    PasswordRejected(PasswordRejected),
    /// "Link not valid": unknown, used, expired or superseded; or the account is disabled, has
    /// another address now, is past its registration window, the product does not admit it, or
    /// password sign-in is off. One answer for all.
    LinkNotValid,
}

impl PasswordReset {
    /// A stable `snake_case` name for logs and metrics labels.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Reset(_) => "reset",
            Self::PasswordRejected(_) => "password_rejected",
            Self::LinkNotValid => "link_not_valid",
        }
    }
}

/// A completed password reset.
#[derive(Debug)]
pub struct ResetDone {
    first_factor: FirstFactor,
    credentials: ResetCredentials,
}

impl ResetDone {
    /// The new password as a first factor, as a password sign-in would give: sign the user in
    /// with it (`AccountStore::lock_first_factor`, then the second factor, which a reset keeps).
    /// The new session is restricted to `Restriction::ReviewAccess` until the review is done,
    /// and it is the reset's (`SessionOrigin::PasswordReset`, kept through a second factor
    /// awaited in a later request): only it finishes the review
    /// (`AccountFlows::finish_access_review`).
    #[must_use]
    pub const fn first_factor(&self) -> FirstFactor {
        self.first_factor
    }

    /// Whether the reset kept or removed what gives access without a sign-in.
    #[must_use]
    pub const fn credentials(&self) -> ResetCredentials {
        self.credentials
    }
}

/// How the reset's steps ended.
enum Steps {
    Done(ResetDone),
    Refused,
}

/// Why the reset transaction rolls back: a failure, or a link gone under the lock (nothing of
/// the reset must commit).
#[derive(Debug)]
enum Abort<E> {
    Failed(FlowError<E>),
    LinkGone,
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
            Self::Failed(_) => "the password reset failed",
            Self::LinkGone => "the reset link is gone",
        })
    }
}

/// The reset by `found` of `account` (as locked, or as read before the lock) under `policy`,
/// with the new password's hash once there is one: the facts the lifecycle decides it by.
fn reset_event<'a>(
    found: &'a FoundLink,
    account: &Account,
    policy: &FlowPolicy,
    password: Option<&'a NewPasswordHash>,
) -> Event<'a> {
    Event::ConfirmReset {
        link: MailedLink(found),
        password,
        address_matches: found
            .target()
            .is_some_and(|target| target.value() == account.email()),
        password_sign_in: policy.password_sign_in() == PasswordSignIn::Enabled,
        admitted: None,
    }
}

impl<H: AccountHooks> AccountFlows<H> {
    /// What the reset by the link `secret` would do, for the reset page before its form: the
    /// confirmation's checks on a plain read, with nothing written ([`ResetPreview`]). The
    /// confirmation makes them again under the account's lock, with the product's profile and
    /// admission.
    ///
    /// # Errors
    ///
    /// A store's error.
    pub async fn preview_password_reset(
        &self,
        secret: &str,
    ) -> Result<ResetPreview, FlowError<H::Error>> {
        let inner = &self.inner;
        let Some((_, live)) = inner.reset_link(secret).await? else {
            return Ok(ResetPreview::LinkNotValid);
        };
        // The reset's own rule, on the state the check before the lock read.
        Ok(match live.reset_credentials() {
            ResetCredentials::Kept => ResetPreview::KeepsCredentials,
            ResetCredentials::Removed => ResetPreview::RemovesCredentials,
        })
    }

    /// Sets a new password by the reset link `secret` (design §3.3): the one way a mailed link
    /// gives access, because it replaces the credential.
    ///
    /// 1. A malformed, unknown, used or expired link, or one the account no longer takes
    ///    (disabled, another address, past its registration window, password sign-in off), is
    ///    refused before any hash: [`PasswordReset::LinkNotValid`].
    /// 2. The new password is hashed once, outside the lock, with the verifier's runtime. The
    ///    product checks its own password rules first.
    /// 3. In one transaction under the account's lock, within the policy's
    ///    [`DeliveryDeadline`](super::DeliveryDeadline): the account is checked again (password
    ///    sign-in read from the policy now, so a link mailed before it was switched off stops
    ///    working), the product's profile and admission are asked (a refusal is audited,
    ///    [`AccountEvent::ResetRefused`](crate::accounts::lifecycle::AccountEvent::ResetRefused),
    ///    with nothing else written). Then, in this order:
    ///    - the password is set, a due password change and a pending address cleared, the
    ///      address proven (an account awaiting activation inside its window becomes proven and
    ///      leaves its window), the access review made due, and the session version bumped
    ///      (every session ends);
    ///    - the reset allowance is cleared and the link consumed (one used meanwhile rolls
    ///      everything back);
    ///    - every other link and code of the account is deleted (an email change awaiting
    ///      confirmation, any purpose): nothing issued before the reset works after it;
    ///    - an account whose address is neither proven nor assumed loses what gives access
    ///      without a sign-in
    ///      ([`AccountHooks::remove_credentials_in`], at the end of the lock order; its second
    ///      factors stay);
    ///    - the "password changed" notice is queued
    ///      ([`FlowMail::PasswordChanged`](super::FlowMail::PasswordChanged)) and the reset
    ///      audited
    ///      ([`AccountEvent::PasswordReset`](crate::accounts::lifecycle::AccountEvent::PasswordReset),
    ///      and
    ///      [`AccountEvent::CredentialsRemoved`](crate::accounts::lifecycle::AccountEvent::CredentialsRemoved)
    ///      when they were removed).
    ///
    /// After the commit the outbox consumer is woken for the notice.
    ///
    /// # Errors
    ///
    /// A store's, the password work's or a hook's error, and `DbError::PastDeadline` past the
    /// deadline. Nothing was written, unless the error says the commit's outcome is unknown
    /// (`DbErrorKind::OutcomeUnknown`): then the reset may have committed.
    pub async fn confirm_password_reset(
        &self,
        secret: &str,
        new_password: &str,
        context: &H::Context,
    ) -> Result<PasswordReset, FlowError<H::Error>> {
        let inner = &self.inner;
        let Some((found, _)) = inner.reset_link(secret).await? else {
            return Ok(PasswordReset::LinkNotValid);
        };
        let new = match inner.credentials.hash_new_password(new_password).await {
            Ok(new) => new,
            Err(NewPasswordError::Rejected(rejected)) => {
                return Ok(PasswordReset::PasswordRejected(rejected));
            }
            Err(NewPasswordError::Work(error)) => return Err(error.into()),
        };
        let retry = inner.policy().delivery_retry();
        let steps = with_transaction_retrying(
            &AuthConnection::new(inner.db()),
            &retry,
            |Attempt { txn, .. }| Box::pin(inner.reset_in(txn, &found, &new, context)),
            |abort: &Abort<H::Error>| match abort {
                Abort::Failed(error) => error.is_retryable(|hook| inner.hooks.is_retryable(hook)),
                Abort::LinkGone => false,
            },
        )
        .await;
        // The notice committed, or may have: wake the outbox consumer.
        if matches!(&steps, Ok(Steps::Done(_)))
            || matches!(&steps, Err(Abort::Failed(FlowError::Database(error))) if error.kind() == aster_forge_db::DbErrorKind::OutcomeUnknown)
        {
            inner.mail_wakeup.notify();
        }
        let answer = match steps {
            Ok(Steps::Done(done)) => PasswordReset::Reset(done),
            Ok(Steps::Refused) | Err(Abort::LinkGone) => PasswordReset::LinkNotValid,
            Err(Abort::Failed(error)) => return Err(error),
        };
        aster_forge_logging::debug!(answer = answer.as_str(), "password reset decided");
        Ok(answer)
    }
}

impl<H: AccountHooks> Inner<H> {
    /// The live reset link `secret` and its account's state, read without a lock, if the account
    /// takes the reset now: the checks before any hash.
    async fn reset_link(
        &self,
        secret: &str,
    ) -> Result<Option<(FoundLink, Live)>, FlowError<H::Error>> {
        let Some(secret) = LinkSecret::parse(secret) else {
            return Ok(None);
        };
        let Some(found) = self
            .tokens
            .find_link(purpose(MailFlow::PasswordReset), &secret)
            .await?
        else {
            return Ok(None);
        };
        let Some(id) = found.subject().account() else {
            return Ok(None);
        };
        let Some(account) = self.accounts.find_in(self.db(), id).await? else {
            return Ok(None);
        };
        // The locked rule, stopping at the hash it asks for once nothing else refuses.
        let live = self.accounts.live_unlocked(&account)?;
        let event = reset_event(&found, &account, &self.policy(), None);
        if !lifecycle::preview(State::Live(live), &event) {
            return Ok(None);
        }
        Ok(Some((found, live)))
    }

    /// The reset transaction: the account under its lock, then [`Event::ConfirmReset`] decided
    /// (the product's profile and admission asked when it needs them) and executed. A refusal
    /// writes only its audit.
    async fn reset_in(
        &self,
        auth: AuthTxn<'_, Open, NoAccount>,
        found: &FoundLink,
        new: &NewPasswordHash,
        context: &H::Context,
    ) -> Result<Steps, Abort<H::Error>> {
        let Some(id) = found.subject().account() else {
            return Ok(Steps::Refused);
        };
        let AccountLock::Held(held) = self
            .accounts
            .lock(auth, id)
            .await
            .map_err(FlowError::from)?
        else {
            return Ok(Steps::Refused);
        };
        let state = State::Live(Live::of(held.account(), held.locked_at()));
        let mut event = reset_event(found, held.account(), &self.policy(), Some(new));
        let decision = loop {
            match lifecycle::next(state, &mut event) {
                Decision::Need(Need::Admits(ask)) => {
                    // The reset's own notice is composed by the executor, outside this answer.
                    let (admitted, _) = self.admission_in(&held, MailFlow::PasswordReset).await?;
                    ask.answer(admitted);
                }
                decision @ (Decision::Next(_) | Decision::Refused(_) | Decision::Need(_)) => {
                    break decision;
                }
            }
        };
        let (transition, refused) = match decision {
            Decision::Next(transition) => (transition, false),
            Decision::Refused(refusal) => (
                Transition {
                    state,
                    effects: Effects {
                        audits: refusal.audits,
                        ..Effects::default()
                    },
                },
                true,
            ),
            Decision::Need(_) => return Err(FlowError::LifecycleMismatch.into()),
        };
        // What the reset decided for the product's credentials, which it tells the product.
        let credentials = transition.effects.hooks.iter().find_map(|hook| match hook {
            Hook::AccountRecovered(credentials) => Some(*credentials),
            Hook::RemoveCredentials | Hook::AccountDeleted | Hook::AccountCreated { .. } => None,
        });
        match self
            .execute_in(held, None, transition, Some(context))
            .await?
        {
            Executed::Kept { .. } if refused => Ok(Steps::Refused),
            Executed::Kept { held, .. } => Ok(Steps::Done(ResetDone {
                first_factor: FirstFactor::after_reset(held.account()),
                credentials: credentials.ok_or(FlowError::LifecycleMismatch)?,
            })),
            Executed::LinkGone => Err(Abort::LinkGone),
            Executed::Deleted(_) | Executed::Removed | Executed::Gone => {
                Err(FlowError::LifecycleMismatch.into())
            }
        }
    }
}
