//! The password reset by a mailed link: [`AccountFlows::preview_password_reset`] and
//! [`AccountFlows::confirm_password_reset`].

use crate::accounts::lifecycle::AccountEvent;
use aster_forge_db::DbError;
use aster_forge_db::transaction::{Attempt, with_transaction_retrying};

use super::deliver::{eligible, fresh_key};
use super::error::FlowError;
use super::hooks::{AccountHooks, AuditedAccount, FlowAudit, FlowMail, MailFlow, NoticeMail};
use super::policy::{FlowPolicy, PasswordSignIn, purpose};
use super::{AccountFlows, Inner};
use crate::accounts::{Account, AccountLock, AccountStore, Held};

use crate::credentials::{NewPasswordError, PasswordHash, PasswordRejected};
use crate::sign_in::FirstFactor;
use crate::stage::{Cooldown, Identity, NoAccount, Open, Token};
use crate::verification::{CooldownSubject, FoundLink, LinkSecret, VerificationSubject};
use crate::{AuthConnection, AuthTxn};

/// What a password reset by a live link would do, for the reset page before the form
/// ([`AccountFlows::preview_password_reset`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum ResetPreview {
    /// The address is proven: passkeys, linked logins and app passwords stay.
    KeepsCredentials,
    /// The address is not proven yet: the reset removes what gives access without a sign-in
    /// (passkeys, linked logins, app or `WebDAV` passwords; second factors stay). The page says so
    /// before the new password is set.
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

/// What a password reset did with what gives access without a sign-in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResetCredentials {
    /// Kept: the address was proven.
    Kept,
    /// Removed (the address was not proven): the product's
    /// `AccountHooks::remove_credentials_in` ran.
    Removed,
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

/// Whether `account` takes a reset by `found` under `policy`: one a reset is mailed to (the
/// delivery's rule), the link's address still its own, password sign-in on. The registration
/// window is judged apart (before the lock by the unlocked clock, under it by the lock's time).
fn takes_reset(account: &Account, found: &FoundLink, policy: &FlowPolicy) -> bool {
    eligible(MailFlow::PasswordReset, account)
        && found
            .target()
            .is_some_and(|target| target.value() == account.email())
        && policy.password_sign_in() == PasswordSignIn::Enabled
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
        let Some((_, account)) = inner.reset_link(secret).await? else {
            return Ok(ResetPreview::LinkNotValid);
        };
        Ok(if account.standing().is_proven() {
            ResetPreview::KeepsCredentials
        } else {
            ResetPreview::RemovesCredentials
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
    ///    [`AccountEvent::ResetRefused`], with nothing else written). Then, in this order:
    ///    - the password is set, a due password change and a pending address cleared, the
    ///      address proven (an account awaiting activation inside its window becomes proven and
    ///      leaves its window), the access review made due, and the session version bumped
    ///      (every session ends);
    ///    - the reset allowance is cleared and the link consumed (one used meanwhile rolls
    ///      everything back);
    ///    - every other link and code of the account is deleted (an email change awaiting
    ///      confirmation, any purpose): nothing issued before the reset works after it;
    ///    - an unproven account loses what gives access without a sign-in
    ///      ([`AccountHooks::remove_credentials_in`], at the end of the lock order; its second
    ///      factors stay);
    ///    - the "password changed" notice is queued ([`FlowMail::PasswordChanged`]) and the
    ///      reset audited ([`AccountEvent::PasswordReset`], and
    ///      [`AccountEvent::CredentialsRemoved`] when they were removed).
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
            |Attempt { txn, .. }| Box::pin(inner.reset_in(txn, &found, new.hash(), context)),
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
    /// The live reset link `secret` and its account, read without a lock, if the account takes
    /// the reset now: the checks before any hash.
    async fn reset_link(
        &self,
        secret: &str,
    ) -> Result<Option<(FoundLink, Account)>, FlowError<H::Error>> {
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
        if !takes_reset(&account, &found, &self.policy())
            || self.accounts.window_ended_unlocked(&account)?
        {
            return Ok(None);
        }
        Ok(Some((found, account)))
    }

    /// The reset transaction: the account under its lock, its checks, the product's profile and
    /// admission, the credentials of an unproven account, the password and the proof, the
    /// session version, the allowance, the link, the notice and the audit.
    async fn reset_in(
        &self,
        auth: AuthTxn<'_, Open, NoAccount>,
        found: &FoundLink,
        hash: &PasswordHash,
        context: &H::Context,
    ) -> Result<Steps, Abort<H::Error>> {
        let Some(id) = found.subject().account() else {
            return Ok(Steps::Refused);
        };
        let AccountLock::Held(mut held) = self
            .accounts
            .lock(auth, id)
            .await
            .map_err(FlowError::from)?
        else {
            return Ok(Steps::Refused);
        };
        let account = held.account().clone();
        if !takes_reset(&account, found, &self.policy()) || AccountStore::window_passed(&held) {
            return self.refuse_reset(held, &account, context).await;
        }
        let Some(profile) = self
            .hooks
            .lock_profile_in(held.auth().transaction(), &account)
            .await
            .map_err(FlowError::Hook)?
        else {
            return self.refuse_reset(held, &account, context).await;
        };
        if !self
            .hooks
            .admits_in(
                held.auth().transaction(),
                &account,
                &profile,
                MailFlow::PasswordReset,
            )
            .await
            .map_err(FlowError::Hook)?
        {
            return self.refuse_reset(held, &account, context).await;
        }
        let credentials = if account.standing().is_proven() {
            ResetCredentials::Kept
        } else {
            ResetCredentials::Removed
        };
        self.accounts
            .reset_password_in(&mut held, hash)
            .await
            .map_err(FlowError::from)?;
        self.accounts
            .bump_session_version(&mut held)
            .await
            .map_err(FlowError::from)?;
        let account = held.account().clone();
        let subject = VerificationSubject::account_of(held.auth()).map_err(FlowError::from)?;
        let cooling = held.advance::<Cooldown>();
        self.cooldowns
            .clear_in(
                cooling.auth(),
                purpose(MailFlow::PasswordReset),
                &[CooldownSubject::Subject(&subject)],
            )
            .await
            .map_err(FlowError::from)?;
        let token = cooling.advance::<Token>();
        // Consumed after the writes: a link used meanwhile rolls them back.
        if self
            .tokens
            .consume_link_in(token.auth(), found.clone())
            .await
            .map_err(FlowError::from)?
            .is_none()
        {
            return Err(Abort::LinkGone);
        }
        // The owner reclaims the account: nothing issued before the reset works after it. Every
        // other link and code of the account goes (an email change awaiting confirmation, an
        // activation, any purpose), so a link the registrant kept can't take the account back.
        self.tokens
            .delete_account_in(token.auth())
            .await
            .map_err(FlowError::from)?;
        let identity = token.advance::<Identity>();
        self.finish_reset_in(identity.auth(), &account, credentials, context)
            .await?;
        Ok(Steps::Done(ResetDone {
            first_factor: FirstFactor::after_reset(&account),
            credentials,
        }))
    }

    /// The reset's last steps, at the end of the lock order: the product's credentials of an
    /// unproven account (its rows and the external identities), the product's own pending changes
    /// ([`AccountHooks::account_recovered_in`]), the notice, and the audit.
    async fn finish_reset_in(
        &self,
        txn: &AuthTxn<'_, Identity>,
        account: &Account,
        credentials: ResetCredentials,
        context: &H::Context,
    ) -> Result<(), FlowError<H::Error>> {
        if credentials == ResetCredentials::Removed {
            // Forge's credentials of the account first: its external identities.
            #[cfg(feature = "external")]
            crate::external::store::delete_account_identities_in(txn).await?;
            self.hooks
                .remove_credentials_in(txn.transaction(), account)
                .await
                .map_err(FlowError::Hook)?;
        }
        // Every reset: the product's own pending changes go too.
        self.hooks
            .account_recovered_in(txn.transaction(), account, credentials)
            .await
            .map_err(FlowError::Hook)?;
        let key = fresh_key(AccountEvent::PasswordReset.as_str())?;
        self.queue_mail_in(
            txn,
            &FlowMail::PasswordChanged(NoticeMail { account, key: &key }),
            context,
        )
        .await?;
        self.audit_in(
            txn,
            &FlowAudit {
                event: AccountEvent::PasswordReset,
                account: AuditedAccount::Live(account),
                actor: None,
                repeat: false,
                key: &key,
            },
            context,
        )
        .await?;
        if credentials == ResetCredentials::Removed {
            self.record_event_in(txn, account, AccountEvent::CredentialsRemoved, context)
                .await?;
        }
        Ok(())
    }

    /// Records a refused reset, with nothing else written.
    async fn refuse_reset(
        &self,
        held: Held<'_>,
        account: &Account,
        context: &H::Context,
    ) -> Result<Steps, Abort<H::Error>> {
        let token: Held<'_, Token> = held.advance();
        self.record_event_in(token.auth(), account, AccountEvent::ResetRefused, context)
            .await?;
        Ok(Steps::Refused)
    }
}
