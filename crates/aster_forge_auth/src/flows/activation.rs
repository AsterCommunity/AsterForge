//! The activation of an account awaiting it: [`AccountFlows::confirm_activation`].

use crate::accounts::lifecycle::{
    self, Decision, Effects, Event, Live, MailedLink, Need, State, Transition,
};
use std::time::Duration;

use aster_forge_db::retry::RetryConfig;
use aster_forge_db::transaction::{Attempt, with_transaction_effects_retrying};
use aster_forge_mail::MailOutboxWake;
use aster_forge_utils::net::ClientAddress;
use aster_forge_validation::identity::login::LoginIdentifier;

use super::error::FlowError;
use super::execute::Executed;
use super::hooks::{AccountHooks, MailFlow};
use super::policy::{PasswordSignIn, purpose};
use super::{AccountFlows, Inner};

/// How the product's verifier judged a password the account flows check.
pub(super) enum PasswordCheck {
    /// The account's password.
    Verified(Account),
    /// Not it (counted by the backoff).
    Wrong,
    /// The verifier's username policy does not parse the account's stored username.
    Unparsable,
    /// The account's bucket backs off.
    Backoff(Duration),
}
use crate::accounts::{Account, AccountLock};
use crate::credentials::{
    CredentialAttempt, CredentialError, CredentialOutcome, CredentialRejectionReason,
};
use crate::sign_in::FirstFactor;
use crate::stage::{NoAccount, Open};
use crate::verification::{FoundLink, LinkSecret};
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
    /// activation with its registration window not ended, active, its session version unchanged
    /// since the password passed, its address still the link's), the product's profile and
    /// admission are asked, the address is proven, the activation allowance cleared, the link
    /// consumed and the activation recorded. A
    /// refused link is recorded ([`AccountEvent::ActivationRefused`](lifecycle::AccountEvent::ActivationRefused)) with nothing else written,
    /// and a wrong password on a live link too ([`AccountEvent::ActivationFailed`](lifecycle::AccountEvent::ActivationFailed), in a short
    /// transaction of its own under the account's lock), only while the account would take the
    /// activation by that link: active, awaiting it with no window or one still running, the link
    /// to its own address (the confirmation's rule); nothing otherwise.
    ///
    /// With password sign-in off, a link mailed before still activates with the password, and
    /// the answer is [`Activation::ActivatedSignInAnotherWay`]. The policy is read once, at the
    /// start. A hash due for a stronger one is not replaced here (the account awaited its
    /// activation, so no login was admitted): the next password sign-in's admission does it. An account whose stored username the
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
                inner.record_failed(&found, context, &retry).await?;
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
        if verified.id() != id {
            return Ok(Activation::LinkNotValid);
        }
        let first_factor = FirstFactor::established(&verified);
        let version = verified.session_version();
        let activated = with_transaction_effects_retrying(
            &AuthConnection::new(inner.db()),
            &retry,
            || MailOutboxWake::new(inner.mail_wakeup.clone()),
            |Attempt { txn, effects, .. }| {
                Box::pin(async {
                    match inner.activate(txn, &found, version, context, effects).await {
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
            // Not a login: nothing is admitted, and the hash waits for the next sign-in's admission.
            CredentialOutcome::Accepted(verified) => {
                PasswordCheck::Verified(verified.account().account().clone())
            }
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

    /// The activation transaction: the account under its lock, then [`Event::ConfirmActivation`]
    /// decided (the product's profile and admission asked when it needs them) and executed. A
    /// refusal writes only its audit.
    async fn activate(
        &self,
        auth: AuthTxn<'_, Open, NoAccount>,
        found: &FoundLink,
        version: SessionVersion,
        context: &H::Context,
        wake: &mut MailOutboxWake,
    ) -> Result<Activated, FlowError<H::Error>> {
        let Some(id) = found.subject().account() else {
            return Ok(Activated::Refused);
        };
        let AccountLock::Held(held) = self.accounts.lock(auth, id).await? else {
            return Ok(Activated::Refused);
        };
        let account = held.account();
        let state = State::Live(Live::of(account, held.locked_at()));
        let mut event = Event::ConfirmActivation {
            link: MailedLink(found),
            address_matches: to_own_address(found, account),
            version_matches: account.session_version() == version,
            admitted: None,
        };
        let decision = loop {
            match lifecycle::next(state, &mut event) {
                Decision::Need(Need::Admits(ask)) => {
                    // The activation composes no mail; its profile has served the admission.
                    let (admitted, _) = self.admission_in(&held, MailFlow::Activation).await?;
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
            Decision::Need(_) => return Err(FlowError::LifecycleMismatch),
        };
        match self
            .execute_in(held, None, transition, Some(context), wake)
            .await?
        {
            Executed::Kept { .. } if refused => Ok(Activated::Refused),
            Executed::Kept { .. } => Ok(Activated::Yes),
            Executed::LinkGone => Ok(Activated::LinkGone),
            Executed::Deleted(_) | Executed::Removed | Executed::Gone => {
                Err(FlowError::LifecycleMismatch)
            }
        }
    }

    /// Records a wrong password on the live activation link `found`, in a transaction of its own
    /// under the account's lock: [`Event::FailActivation`] decided and executed, so only while
    /// the account would take that activation (nothing when it is gone, or would refuse it).
    async fn record_failed(
        &self,
        found: &FoundLink,
        context: &H::Context,
        retry: &RetryConfig,
    ) -> Result<(), FlowError<H::Error>> {
        let Some(id) = found.subject().account() else {
            return Ok(());
        };
        with_transaction_effects_retrying(
            &AuthConnection::new(self.db()),
            retry,
            || MailOutboxWake::new(self.mail_wakeup.clone()),
            |Attempt { txn, effects, .. }| {
                Box::pin(async {
                    let AccountLock::Held(held) = self.accounts.lock(txn, id).await? else {
                        return Ok(());
                    };
                    let account = held.account();
                    let state = State::Live(Live::of(account, held.locked_at()));
                    let mut event = Event::FailActivation {
                        address_matches: to_own_address(found, account),
                    };
                    let transition = match lifecycle::next(state, &mut event) {
                        Decision::Next(transition) => transition,
                        Decision::Refused(_) => return Ok(()),
                        Decision::Need(_) => return Err(FlowError::LifecycleMismatch),
                    };
                    match self
                        .execute_in(held, None, transition, Some(context), effects)
                        .await?
                    {
                        Executed::Kept { .. } => Ok(()),
                        Executed::Deleted(_)
                        | Executed::Removed
                        | Executed::Gone
                        | Executed::LinkGone => Err(FlowError::LifecycleMismatch),
                    }
                })
            },
            |error: &FlowError<H::Error>| error.is_retryable(|hook| self.hooks.is_retryable(hook)),
        )
        .await
    }
}

/// Whether the activation link `found` goes to `account`'s address now: the fact both the
/// confirmation and the record of a wrong password give the lifecycle.
fn to_own_address(found: &FoundLink, account: &Account) -> bool {
    found
        .target()
        .is_some_and(|target| target.value() == account.email())
}
