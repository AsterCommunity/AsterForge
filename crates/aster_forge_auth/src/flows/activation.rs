//! The activation of an account awaiting it: [`AccountFlows::confirm_activation`].

use crate::accounts::lifecycle::AccountEvent;
use std::time::Duration;

use aster_forge_db::retry::RetryConfig;
use aster_forge_db::transaction::{Attempt, with_transaction_retrying};
use aster_forge_utils::net::ClientAddress;
use aster_forge_validation::identity::login::LoginIdentifier;

use super::deliver::fresh_key;
use super::error::FlowError;
use super::hooks::{AccountHooks, AuditedAccount, FlowAudit, MailFlow};
use super::policy::{PasswordSignIn, purpose};
use super::{AccountFlows, Inner};

/// How the product's verifier judged a password the account flows check.
pub(super) enum PasswordCheck {
    /// The account's password.
    Verified(VerifiedCredential<LoginAccount, LoginIdentifier>),
    /// Not it (counted by the backoff).
    Wrong,
    /// The verifier's username policy does not parse the account's stored username.
    Unparsable,
    /// The account's bucket backs off.
    Backoff(Duration),
}
use crate::accounts::{Account, AccountLock, AccountStatus, EmailStanding, Held, LoginAccount};
use crate::credentials::{
    CredentialAttempt, CredentialError, CredentialOutcome, CredentialRejectionReason,
    VerifiedCredential,
};
use crate::sign_in::FirstFactor;
use crate::stage::{Cooldown, NoAccount, Open, Token};
use crate::verification::{CooldownSubject, FoundLink, LinkSecret, VerificationSubject};
use crate::{AuthConnection, AuthTxn, SessionVersion};

/// The answer to [`AccountFlows::confirm_activation`].
#[derive(Debug)]
#[must_use]
pub enum Activation {
    /// Activated: the address is proven. The password passed, so this is a first factor: go on
    /// to the sign-in (`AccountStore::lock_first_factor`, then the second factor).
    Activated(FirstFactor),
    /// Activated, but password sign-in is off: "sign in another way". No first factor.
    ActivatedSignInAnotherWay,
    /// "Link not valid": unknown, used, expired or superseded; or the account is no longer
    /// awaiting activation, is disabled, has another address now, or is not admitted. One
    /// answer for all.
    LinkNotValid,
    /// The password is wrong; the backoff counted it.
    WrongPassword,
    /// The account's sign-in backs off: nothing was checked (429).
    Backoff {
        /// How long until the next attempt is admitted.
        retry_after: Duration,
    },
}

impl Activation {
    /// A stable `snake_case` name for logs and metrics labels.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Activated(_) => "activated",
            Self::ActivatedSignInAnotherWay => "activated_sign_in_another_way",
            Self::LinkNotValid => "link_not_valid",
            Self::WrongPassword => "wrong_password",
            Self::Backoff { .. } => "backoff",
        }
    }
}

/// How the activation's steps ended.
enum Activated {
    Yes,
    Refused,
    /// The link was used, superseded or expired since it was found: the steps before are rolled
    /// back ([`Abort::LinkGone`]).
    LinkGone,
}

/// Why the activation transaction rolls back: a failure, or a link gone under the lock (its
/// proof and clearing must not commit).
#[derive(Debug)]
enum Abort<E> {
    Failed(FlowError<E>),
    LinkGone,
}

impl<E> From<aster_forge_db::DbError> for Abort<E> {
    fn from(error: aster_forge_db::DbError) -> Self {
        Self::Failed(FlowError::Database(error))
    }
}

impl<E> std::fmt::Display for Abort<E> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Failed(_) => formatter.write_str("the activation failed"),
            Self::LinkGone => formatter.write_str("the activation link is gone"),
        }
    }
}

impl<H: AccountHooks> AccountFlows<H> {
    /// Activates the account an activation link names, with its password (D1: the link alone
    /// is not enough). A malformed, unknown or dead link is refused at once, with no hash; then
    /// the password is checked with the product's verifier and its backoff (one hash), and, in
    /// one transaction under the account's lock, the account is checked again (awaiting
    /// activation, active, its session version unchanged since the password passed, its address
    /// still the link's), the product's profile and admission are asked, the address is proven,
    /// the activation allowance cleared, the link consumed and the activation recorded. A
    /// refused link is recorded ([`AccountEvent::ActivationRefused`]) with nothing else written,
    /// and a wrong password on a live link too ([`AccountEvent::ActivationFailed`], in a short
    /// transaction of its own under the account's lock).
    ///
    /// With password sign-in off, a link mailed before still activates with the password, and
    /// the answer is [`Activation::ActivatedSignInAnotherWay`]. The policy is read once, at the
    /// start. A hash due for a stronger one
    /// ([`VerifiedCredential::needs_rehash`](crate::credentials::VerifiedCredential::needs_rehash)) is not
    /// replaced here: the next password sign-in does it. An account whose stored username the
    /// verifier's policy no longer parses cannot activate: [`Activation::LinkNotValid`], with a
    /// WARN.
    ///
    /// # Errors
    ///
    /// A store's, the password work's or a hook's error; nothing was written but the audit of a
    /// wrong password, when that failed afterwards.
    pub async fn confirm_activation(
        &self,
        secret: &str,
        password: &str,
        source: ClientAddress,
        context: &H::Context,
    ) -> Result<Activation, FlowError<H::Error>> {
        let inner = &self.inner;
        let policy = inner.policy();
        // The activation's transactions end within the policy's delivery deadline: past it, the
        // statement in flight is cancelled on the server and the activation fails.
        let retry = policy.delivery_retry();
        let Some(secret) = LinkSecret::parse(secret) else {
            return Ok(Activation::LinkNotValid);
        };
        let Some(found) = inner
            .tokens
            .find_link(purpose(MailFlow::Activation), &secret)
            .await?
        else {
            return Ok(Activation::LinkNotValid);
        };
        let Some(id) = found.subject().account() else {
            return Ok(Activation::LinkNotValid);
        };
        let Some(account) = inner.accounts.find_in(inner.db(), id).await? else {
            return Ok(Activation::LinkNotValid);
        };
        let verified = match inner.verify(&account, password, source).await? {
            PasswordCheck::Verified(verified) => verified,
            PasswordCheck::Wrong => {
                inner.record_failed(id, context, &retry).await?;
                return Ok(Activation::WrongPassword);
            }
            PasswordCheck::Unparsable => {
                aster_forge_logging::warn!(
                    account = id.get(),
                    "activation refused: the verifier's username policy does not parse the \
                     account's username"
                );
                return Ok(Activation::LinkNotValid);
            }
            PasswordCheck::Backoff(retry_after) => return Ok(Activation::Backoff { retry_after }),
        };
        if verified.account().account().id() != id {
            return Ok(Activation::LinkNotValid);
        }
        let first_factor = FirstFactor::password(&verified);
        let version = verified.account().account().session_version();
        let activated = with_transaction_retrying(
            &AuthConnection::new(inner.db()),
            &retry,
            |Attempt { txn, .. }| {
                Box::pin(async {
                    match inner.activate(txn, &found, version, context).await {
                        Ok(Activated::LinkGone) => Err(Abort::LinkGone),
                        Ok(activated) => Ok(activated),
                        Err(error) => Err(Abort::Failed(error)),
                    }
                })
            },
            |abort: &Abort<H::Error>| match abort {
                Abort::Failed(error) => error.is_retryable(|hook| inner.hooks.is_retryable(hook)),
                Abort::LinkGone => false,
            },
        )
        .await;
        let answer = match activated {
            Ok(Activated::Yes) => match policy.password_sign_in() {
                PasswordSignIn::Enabled => Activation::Activated(first_factor),
                PasswordSignIn::Disabled => Activation::ActivatedSignInAnotherWay,
            },
            // `activate` answers `LinkGone` only for the callback to roll back as `Abort::LinkGone`.
            Ok(Activated::Refused | Activated::LinkGone) | Err(Abort::LinkGone) => {
                Activation::LinkNotValid
            }
            Err(Abort::Failed(error)) => return Err(error),
        };
        aster_forge_logging::debug!(answer = answer.as_str(), "account activation decided");
        Ok(answer)
    }
}

impl<H: AccountHooks> Inner<H> {
    /// Checks `password` for `account` with the product's verifier (its backoff, one hash), by
    /// the account's username, as a sign-in would: the activation's and the password change's
    /// check.
    pub(super) async fn verify(
        &self,
        account: &Account,
        password: &str,
        source: ClientAddress,
    ) -> Result<PasswordCheck, FlowError<H::Error>> {
        let attempt = CredentialAttempt {
            identifier: account.username(),
            password,
            source,
        };
        let outcome = self
            .credentials
            .verify(attempt, |identifier: &LoginIdentifier| {
                let identifier = identifier.clone();
                async move {
                    self.accounts
                        .find_any_login_in(self.db(), &identifier)
                        .await
                }
            })
            .await
            .map_err(|error| match error {
                CredentialError::Lookup(error) => FlowError::Accounts(error),
                CredentialError::PasswordWork(error) => FlowError::PasswordWork(error),
            })?;
        Ok(match outcome {
            CredentialOutcome::Accepted(verified) => PasswordCheck::Verified(verified),
            CredentialOutcome::Rejected(rejection)
                if matches!(
                    rejection.reason(),
                    CredentialRejectionReason::MalformedIdentifier
                ) =>
            {
                PasswordCheck::Unparsable
            }
            CredentialOutcome::Rejected(_) => PasswordCheck::Wrong,
            CredentialOutcome::Backoff {
                retry_after_seconds,
            } => PasswordCheck::Backoff(Duration::from_secs(retry_after_seconds)),
        })
    }

    /// The activation transaction: the account under its lock, then its checks, the product's
    /// profile and admission, the proof, the allowance cleared, the link consumed, the audit.
    async fn activate(
        &self,
        auth: AuthTxn<'_, Open, NoAccount>,
        found: &FoundLink,
        version: SessionVersion,
        context: &H::Context,
    ) -> Result<Activated, FlowError<H::Error>> {
        let Some(id) = found.subject().account() else {
            return Ok(Activated::Refused);
        };
        let AccountLock::Held(mut held) = self.accounts.lock(auth, id).await? else {
            return Ok(Activated::Refused);
        };
        let account = held.account().clone();
        if !awaits_activation(&account, version, found) {
            return self.refuse(held, &account, context).await;
        }
        let Some(profile) = self
            .hooks
            .lock_profile_in(held.auth().transaction(), &account)
            .await
            .map_err(FlowError::Hook)?
        else {
            return self.refuse(held, &account, context).await;
        };
        if !self
            .hooks
            .admits_in(
                held.auth().transaction(),
                &account,
                &profile,
                MailFlow::Activation,
            )
            .await
            .map_err(FlowError::Hook)?
        {
            return self.refuse(held, &account, context).await;
        }
        self.accounts
            .write_in(&mut held, &crate::accounts::lifecycle::Write::Prove)
            .await?;
        let subject = VerificationSubject::account_of(held.auth())?;
        let cooling = held.advance::<Cooldown>();
        self.cooldowns
            .clear_in(
                cooling.auth(),
                purpose(MailFlow::Activation),
                &[CooldownSubject::Subject(&subject)],
            )
            .await?;
        let token = cooling.advance::<Token>();
        // Consumed last: a link used meanwhile rolls back the proof and the clearing.
        if self
            .tokens
            .consume_link_in(token.auth(), found.clone())
            .await?
            .is_none()
        {
            return Ok(Activated::LinkGone);
        }
        self.record_event_in(token.auth(), &account, AccountEvent::Activated, context)
            .await?;
        Ok(Activated::Yes)
    }

    /// Records a wrong password on a live activation link, in a transaction of its own under the
    /// account's lock (nothing when the account is gone).
    async fn record_failed(
        &self,
        id: crate::AccountId,
        context: &H::Context,
        retry: &RetryConfig,
    ) -> Result<(), FlowError<H::Error>> {
        with_transaction_retrying(
            &AuthConnection::new(self.db()),
            retry,
            |Attempt { txn, .. }| {
                Box::pin(async {
                    let AccountLock::Held(held) = self.accounts.lock(txn, id).await? else {
                        return Ok(());
                    };
                    let account = held.account().clone();
                    let token: Held<'_, Token> = held.advance();
                    self.record_event_in(
                        token.auth(),
                        &account,
                        AccountEvent::ActivationFailed,
                        context,
                    )
                    .await
                })
            },
            |error: &FlowError<H::Error>| error.is_retryable(|hook| self.hooks.is_retryable(hook)),
        )
        .await
    }

    /// Records a refused activation, with nothing else written.
    async fn refuse(
        &self,
        held: Held<'_>,
        account: &Account,
        context: &H::Context,
    ) -> Result<Activated, FlowError<H::Error>> {
        let token: Held<'_, Token> = held.advance();
        self.record_event_in(
            token.auth(),
            account,
            AccountEvent::ActivationRefused,
            context,
        )
        .await?;
        Ok(Activated::Refused)
    }

    /// Writes the audit row of `event` for `account`, composed by the product
    /// ([`AccountHooks::flow_audit`]), in `txn` under the event's own key.
    pub(super) async fn record_event_in<S>(
        &self,
        txn: &AuthTxn<'_, S>,
        account: &Account,
        event: AccountEvent,
        context: &H::Context,
    ) -> Result<(), FlowError<H::Error>> {
        let key = fresh_key(event.as_str())?;
        self.audit_in(
            txn,
            &FlowAudit {
                event,
                account: AuditedAccount::Live(account),
                actor: None,
                repeat: false,
                key: &key,
            },
            context,
        )
        .await
    }
}

/// Whether the account, as locked, still takes the activation the link was found for: awaiting
/// activation, active, its session version the one the password passed at, and its address the
/// link's.
fn awaits_activation(account: &Account, version: SessionVersion, found: &FoundLink) -> bool {
    account.status() == AccountStatus::Active
        && matches!(account.standing(), EmailStanding::AwaitingActivation)
        && account.session_version() == version
        && found
            .target()
            .is_some_and(|target| target.value() == account.email())
}
