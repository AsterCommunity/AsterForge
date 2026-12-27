//! The mail step (K8, design §3.6): an address a provider doesn't vouch for is confirmed by a link
//! mailed to it, opened (or pasted) in the browser that started the sign-in.
//! [`ExternalFlows::request_email_verification`], [`ExternalFlows::confirm_email_verification`].

use std::time::Duration;

use crate::flows::{ExternalStep, FlowError, ProviderAccount, ProviderCreated, ProviderEvidence};
use crate::sign_in::FirstFactor;
use crate::stage::{Cooldown, Flow, Identity, NoAccount, Open, Provider, Token};
use crate::verification::{
    Allowance, AllowanceCount, AllowanceDecision, AllowanceWindow, CooldownPeriod, CooldownSubject,
    FoundLink, Lifetime, LinkSecret, TokenTtl, VerificationFieldProblem, VerificationPurpose,
    VerificationStoreError, VerificationSubject, VerificationTarget,
};
use crate::{AuthConnection, AuthTxn};
use aster_forge_crypto::Sha256Hasher;
use aster_forge_db::transaction::{
    Attempt, with_transaction, with_transaction_effects_retrying, with_transaction_retrying,
};
use aster_forge_mail::MailOutboxWake;
use aster_forge_utils::reverse_dns::ReverseDns;
use aster_forge_utils::url::{PublicOrigin, RequestOrigin};
use aster_forge_validation::email::NormalizedEmail;
use chrono::{DateTime, Utc};

use super::callback::PendingLink;
use super::create::usernames;
use super::policy::MailAvailability;
use super::start::BrowserProofs;
use super::{ExternalFlowError, ExternalFlows, ExternalHooks};
use crate::cookies::{Answered, CookieHeaders};
use crate::external::store::flows::{BrowserBinding, FlowHash, FlowLifetime, PendingFlow};
use crate::external::store::identities::link::{LinkOutcome, NewIdentity, ProfileSnapshot};

/// The purpose of the mail step's links and its allowances.
pub const EXTERNAL_MAIL_STEP: VerificationPurpose = VerificationPurpose::new(ReverseDns::new(
    "com.astercosm.forge.external_auth.mail-step",
));

/// How long asking for mail keeps a pending flow (and its link) alive: 15 minutes from the ask.
const STEP_SECS: u32 = 900;

/// The latest a pending flow lives, from the callback that made it: 60 minutes. The browser's
/// sign-in cookie covers it (its `Max-Age`, `COOKIE_MAX_AGE`).
pub(super) const STEP_CAP_SECS: u32 = 3600;

/// What [`ExternalFlows::request_email_verification`] answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum MailStepRequest {
    /// "Check your mail": also when the address's own allowance is used up (nothing mailed then).
    Sent,
    /// The identity's allowance is used up: nothing written. Answer `429`.
    Limited {
        /// How long until it may ask again.
        retry_after: Duration,
    },
    /// The flow is gone, expired, or another browser's: "start again". Nothing written.
    StartAgain,
    /// Not an address. Nothing written.
    InvalidAddress,
    /// The provider is off, or the address is outside its domain list. Nothing written.
    Refused(MailStepRejection),
}

/// Why the mail step signs nobody in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MailStepRejection {
    /// The provider is gone or off.
    ProviderUnavailable,
    /// The address is outside the provider's domain list.
    DomainNotAllowed,
    /// The instance takes no new accounts.
    RegistrationClosed,
    /// The instance has no mail configured: nothing is stored or mailed.
    MailUnavailable,
    /// The identity was linked meanwhile: "sign in with the provider again".
    SignInWithProviderAgain,
    /// No free username came of the provider's claims: "try again".
    TryAgain,
    /// The provider changed during the step: "start again".
    ProviderChanged,
}

/// What [`ExternalFlows::confirm_email_verification`] decided.
#[derive(Debug)]
#[must_use]
pub enum MailStepConfirmation {
    /// The address was free: the account was created (proven by its mailbox), linked and signed
    /// in. Continue with the second factor as for any sign-in. The product's page posts the
    /// mailed link ([`LinkPage`](crate::flows::LinkPage)), so that request's source check
    /// ([`BrowserSessions::check_source`](crate::browser::BrowserSessions::check_source)) gives
    /// the proof the session's cookies take.
    SignedIn {
        /// The provider's factor, for the account as read under its lock.
        first_factor: FirstFactor,
        /// Where the browser goes after.
        return_path: String,
    },
    /// An account has the address: its owner signs in, then links on the link page with the same
    /// pending sign-in. The link stays unused.
    SignInToLink {
        /// Where the browser goes after.
        return_path: String,
    },
    /// The link was opened elsewhere (another browser, a mail scanner), or it or its flow is gone:
    /// "paste it in the window where you started". Nothing written.
    PasteInStartingWindow,
    /// Nobody signs in.
    Rejected(MailStepRejection),
}

/// Why a mail step's transaction rolls back.
enum Abort<E> {
    Failed(ExternalFlowError<E>),
    Limited(Duration),
    Refused(MailStepRejection),
    Paste,
}

impl<E> From<ExternalFlowError<E>> for Abort<E> {
    fn from(error: ExternalFlowError<E>) -> Self {
        Self::Failed(error)
    }
}

impl<E> From<crate::flows::FlowError<E>> for Abort<E> {
    fn from(error: crate::flows::FlowError<E>) -> Self {
        Self::Failed(ExternalFlowError::Flow(error))
    }
}

impl<E> From<crate::external::store::ExternalAuthStoreError> for Abort<E> {
    fn from(error: crate::external::store::ExternalAuthStoreError) -> Self {
        Self::Failed(ExternalFlowError::Store(error))
    }
}

impl<E> From<crate::verification::VerificationStoreError> for Abort<E> {
    fn from(error: crate::verification::VerificationStoreError) -> Self {
        Self::Failed(ExternalFlowError::Tokens(error))
    }
}

impl<E> From<crate::verification::CooldownStoreError> for Abort<E> {
    fn from(error: crate::verification::CooldownStoreError) -> Self {
        Self::Failed(ExternalFlowError::Cooldowns(error))
    }
}

impl<E> From<aster_forge_db::DbError> for Abort<E> {
    fn from(error: aster_forge_db::DbError) -> Self {
        Self::Failed(ExternalFlowError::Database(error))
    }
}

impl<E> std::fmt::Display for Abort<E> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Failed(_) => "the mail step failed",
            Self::Limited(_) => "the identity's mail allowance is used up",
            Self::Refused(_) => "the mail step was refused",
            Self::Paste => "the mail step's flow or link is gone",
        })
    }
}

impl<H: ExternalHooks> ExternalFlows<H> {
    /// Mails a link that confirms `email` for the pending sign-in `link`, in the browser that
    /// started it (`browser`). **Reads no account.** In one transaction: the flow (this browser,
    /// live) is kept alive 15 minutes from now (at most 60 after its callback), the identity's
    /// allowance (used up: [`MailStepRequest::Limited`], nothing written) and the address's (used
    /// up: [`MailStepRequest::Sent`], nothing mailed), the link (target: the address, bound to the
    /// flow; the same one while half its lifetime is left; it ends with the flow), the provider
    /// locked and re-read (off, the address outside its list, registration closed, mail
    /// unavailable: refused, the transaction rolls back and nothing is written), and the
    /// mail ([`FlowMail::ExternalMailStep`](crate::flows::FlowMail::ExternalMailStep),
    /// naming the provider and the external account). Not audited: nobody is signed in; one INFO
    /// event names the provider and the outcome, never the address.
    ///
    /// The link points at the public origin `request` names, else the first.
    ///
    /// # Errors
    ///
    /// `FlowError::NoPublicOrigin` (in [`ExternalFlowError::Flow`]) while no public origin is
    /// configured, before anything is read; a store's or a hook's error.
    pub async fn request_email_verification(
        &self,
        link: &PendingLink,
        cookies: CookieHeaders<'_>,
        email: &str,
        request: &RequestOrigin,
        context: &H::Context,
    ) -> Result<Answered<MailStepRequest>, ExternalFlowError<H::Error>> {
        let origin = self
            .accounts
            .policy()
            .link_origin(request)
            .map_err(FlowError::<H::Error>::from)?;
        let browser = &BrowserProofs::read(cookies);
        let Ok(address) = NormalizedEmail::parse(email) else {
            return Ok(Answered::new(MailStepRequest::InvalidAddress, Vec::new()));
        };
        let hooks = self.accounts.hooks();
        let asked = with_transaction_effects_retrying(
            &AuthConnection::new(self.accounts.db()),
            &self.retry,
            || MailOutboxWake::new(self.accounts.mail_wakeup().clone()),
            |Attempt { txn, effects, .. }| {
                Box::pin(self.ask_in(txn, link, browser, &address, &origin, context, effects))
            },
            |abort: &Abort<H::Error>| match abort {
                Abort::Failed(error) => error.is_retryable(|hook| hooks.is_retryable(hook)),
                Abort::Limited(_) | Abort::Refused(_) | Abort::Paste => false,
            },
        )
        .await;
        let (answer, provider) = match asked {
            Ok((_, provider)) => (MailStepRequest::Sent, Some(provider)),
            Err(Abort::Limited(retry_after)) => (MailStepRequest::Limited { retry_after }, None),
            Err(Abort::Refused(why)) => (MailStepRequest::Refused(why), None),
            Err(Abort::Paste) => (MailStepRequest::StartAgain, None),
            Err(Abort::Failed(error)) => return Err(error),
        };
        aster_forge_logging::info!(
            provider = provider.map(crate::external::store::ProviderId::get),
            outcome = mail_step_outcome(answer),
            "external mail step asked"
        );
        // "Start again" wrote nothing: the cookie clears if its flow is over. Every other answer
        // keeps the flow live, and its cookie.
        let cookies = match answer {
            MailStepRequest::StartAgain => {
                self.clear_ended(&FlowHash::of(link.as_str()), browser)
                    .await?
            }
            MailStepRequest::Sent
            | MailStepRequest::Limited { .. }
            | MailStepRequest::Refused(_)
            | MailStepRequest::InvalidAddress => None,
        };
        Ok(Answered::new(answer, cookies.into_iter().collect()))
    }

    /// The ask's transaction: whether a mail went, and the flow's provider.
    #[expect(
        clippy::too_many_arguments,
        reason = "an ask carries the transaction, pending link, browser, address, origin, context and the transaction's wake"
    )]
    async fn ask_in(
        &self,
        auth: AuthTxn<'_, Open, NoAccount>,
        link: &PendingLink,
        browser: &BrowserProofs<'_>,
        address: &NormalizedEmail,
        origin: &PublicOrigin,
        context: &H::Context,
        wake: &mut MailOutboxWake,
    ) -> Result<(bool, crate::external::store::ProviderId), Abort<H::Error>> {
        let auth = auth.advance::<Flow>();
        let flow_hash = FlowHash::of(link.as_str());
        let (flow, expires_at) = self.extend_in(&auth, &flow_hash, browser).await?;
        let identity = identity_subject(&flow);
        let flow_subject = flow_subject(&flow_hash);
        let auth = auth.advance::<Cooldown>();
        let windows = step_allowance()?;
        if let AllowanceDecision::UsedUp { retry_after } = self
            .accounts
            .cooldowns()
            .try_take_in(
                &auth,
                &EXTERNAL_MAIL_STEP,
                &[CooldownSubject::Subject(&identity)],
                &windows,
            )
            .await?
        {
            return Err(Abort::Limited(retry_after));
        }
        let address_open = matches!(
            self.accounts
                .cooldowns()
                .try_take_in(
                    &auth,
                    &EXTERNAL_MAIL_STEP,
                    &[CooldownSubject::Address(address)],
                    &windows
                )
                .await?,
            AllowanceDecision::Taken
        );
        let auth = auth.advance::<Token>();
        // The address's allowance used up: no link either, only the same answer.
        let mailed = if address_open {
            let target =
                VerificationTarget::new(address.as_str())?.with_binding(flow_hash.as_str())?;
            let tokens = self.accounts.tokens();
            let plan = tokens
                .plan_link_in(&auth, &EXTERNAL_MAIL_STEP, &flow_subject, Some(&target))
                .await?;
            let lifetime = Lifetime::new(TokenTtl::secs::<900>()).not_after(expires_at);
            // The flow may end between the flow store's reading and the token store's: at the
            // cap, the link would outlive it. Start again, as for a flow already gone.
            match tokens.mail_link_in(&auth, plan, lifetime).await {
                Ok(mailed) => Some(mailed),
                Err(VerificationStoreError::InvalidEntry {
                    problem: VerificationFieldProblem::NotInTheFuture,
                    ..
                }) => return Err(Abort::Paste),
                Err(error) => return Err(error.into()),
            }
        } else {
            None
        };
        let auth = auth.advance::<Provider>();
        let Some(policy) = self.policy_of(&auth, flow.provider).await? else {
            return Err(Abort::Refused(MailStepRejection::ProviderUnavailable));
        };
        if !policy.admits(address) {
            return Err(Abort::Refused(MailStepRejection::DomainNotAllowed));
        }
        if !policy.registration_open {
            return Err(Abort::Refused(MailStepRejection::RegistrationClosed));
        }
        if policy.mail == MailAvailability::Unavailable {
            return Err(Abort::Refused(MailStepRejection::MailUnavailable));
        }
        if let Some(mailed) = &mailed {
            let step = ExternalStep {
                to: address,
                origin,
                link: mailed.secret(),
                expires_at: mailed.expires_at(),
                provider: &policy.display_name,
                external_account: external_account(&flow),
                pending: link.as_str(),
            };
            self.accounts
                .mail_external_step_in(&auth, step, context, wake)
                .await?;
        }
        Ok((mailed.is_some(), flow.provider))
    }

    /// The live flow of `flow_hash` in one of `browser`'s cookies, kept alive for the step, and
    /// its new expiry.
    async fn extend_in<S: crate::stage::Holder>(
        &self,
        auth: &AuthTxn<'_, Flow, S>,
        flow_hash: &FlowHash,
        browser: &BrowserProofs<'_>,
    ) -> Result<(PendingFlow, DateTime<Utc>), Abort<H::Error>> {
        let (step, cap) = (
            FlowLifetime::from_secs(STEP_SECS)?,
            FlowLifetime::from_secs(STEP_CAP_SECS)?,
        );
        for binding in browser.bindings() {
            if let Some(flow) = self
                .stores
                .flows
                .lock_pending_in(auth, flow_hash, &binding)
                .await?
            {
                let Some(expires_at) = self
                    .stores
                    .flows
                    .extend_pending_in(auth, flow_hash, &binding, step, cap)
                    .await?
                else {
                    return Err(Abort::Paste);
                };
                return Ok((flow, expires_at));
            }
        }
        Err(Abort::Paste)
    }

    /// Confirms the mail step with the link `secret` mailed for the pending sign-in `link`, in the
    /// browser that started it. Elsewhere, or for a dead link or flow:
    /// [`MailStepConfirmation::PasteInStartingWindow`], nothing written. Then, under the provider's
    /// lock, with the address proven by its mailbox: no account has it and registration is open
    /// (whatever the provider's account creation): the account is created (proven, no password),
    /// the identity linked, the link and the flow spent; an account has it: its owner signs in to
    /// link (the link stays unused; a mailbox never links); registration closed: refused; the
    /// identity linked meanwhile: "sign in with the provider again".
    ///
    /// # Errors
    ///
    /// A store's or a hook's error.
    pub async fn confirm_email_verification(
        &self,
        secret: &str,
        link: &PendingLink,
        cookies: CookieHeaders<'_>,
        context: &H::Context,
    ) -> Result<Answered<MailStepConfirmation>, ExternalFlowError<H::Error>> {
        let browser = &BrowserProofs::read(cookies);
        let flow_hash = FlowHash::of(link.as_str());
        let (answer, consumed) = self.confirm(secret, &flow_hash, browser, context).await?;
        // Signed in: the committed confirmation consumed the flow, whose own row names the
        // cookie. Any other answer committed nothing: the cookie clears if the flow is over.
        let cookies = match consumed {
            Some(binding) => browser.clear_of(&binding),
            None => self.clear_ended(&flow_hash, browser).await?,
        };
        Ok(Answered::new(answer, cookies.into_iter().collect()))
    }

    /// [`Self::confirm_email_verification`]'s decision, with the binding of the flow it consumed
    /// when it committed one.
    async fn confirm(
        &self,
        secret: &str,
        flow_hash: &FlowHash,
        browser: &BrowserProofs<'_>,
        context: &H::Context,
    ) -> Result<(MailStepConfirmation, Option<BrowserBinding>), ExternalFlowError<H::Error>> {
        let flow_hash = flow_hash.clone();
        let Some(found) = self.found_link(secret, &flow_hash).await? else {
            return Ok((MailStepConfirmation::PasteInStartingWindow, None));
        };
        let Some((flow, address)) = self.flow_of(&found, &flow_hash, browser).await? else {
            return Ok((MailStepConfirmation::PasteInStartingWindow, None));
        };
        if self
            .stores
            .identities
            .find(&flow.namespace, &flow.subject)
            .await?
            .is_some()
        {
            return Ok((
                MailStepConfirmation::Rejected(MailStepRejection::SignInWithProviderAgain),
                None,
            ));
        }
        if self
            .accounts
            .account_store()
            .find_by_email_in(self.accounts.db(), &address)
            .await?
            .is_some()
        {
            return Ok((
                MailStepConfirmation::SignInToLink {
                    return_path: flow.return_path,
                },
                None,
            ));
        }
        let hooks = self.accounts.hooks();
        let created = with_transaction_retrying(
            &AuthConnection::new(self.accounts.db()),
            &self.retry,
            |Attempt { txn, .. }| {
                Box::pin(self.create_confirmed_in(txn, &found, &flow, &address, browser, context))
            },
            |abort: &Abort<H::Error>| match abort {
                Abort::Failed(error) => error.is_retryable(|hook| hooks.is_retryable(hook)),
                Abort::Limited(_) | Abort::Refused(_) | Abort::Paste => false,
            },
        )
        .await;
        match created {
            Ok(answer) => Ok(answer),
            Err(Abort::Refused(why)) => Ok((MailStepConfirmation::Rejected(why), None)),
            Err(Abort::Paste | Abort::Limited(_)) => {
                Ok((MailStepConfirmation::PasteInStartingWindow, None))
            }
            Err(Abort::Failed(error)) => Err(error),
        }
    }

    /// The live link of `secret`, if it was mailed for the flow `flow_hash`.
    async fn found_link(
        &self,
        secret: &str,
        flow_hash: &FlowHash,
    ) -> Result<Option<FoundLink>, ExternalFlowError<H::Error>> {
        let Some(secret) = LinkSecret::parse(secret) else {
            return Ok(None);
        };
        let found = self
            .accounts
            .tokens()
            .find_link(&EXTERNAL_MAIL_STEP, &secret)
            .await
            .map_err(ExternalFlowError::Tokens)?;
        Ok(found.filter(|found| {
            found
                .target()
                .is_some_and(|target| target.binding() == Some(flow_hash.as_str()))
        }))
    }

    /// The flow `found` was mailed for, live in one of `browser`'s cookies, read without a lock,
    /// and the address the link confirms.
    async fn flow_of(
        &self,
        found: &FoundLink,
        flow_hash: &FlowHash,
        browser: &BrowserProofs<'_>,
    ) -> Result<Option<(PendingFlow, NormalizedEmail)>, ExternalFlowError<H::Error>> {
        let Some(address) = found
            .target()
            .and_then(|target| NormalizedEmail::parse(target.value()).ok())
        else {
            return Ok(None);
        };
        // Live: a flow declined, linked or expired confirms nothing, whatever its link.
        let flow = with_transaction(&AuthConnection::new(self.accounts.db()), async |auth| {
            self.live_flow_in(&auth.advance::<Flow>(), flow_hash, browser)
                .await
        })
        .await?;
        Ok(flow.map(|flow| (flow, address)))
    }

    /// The account of a confirmed address: created, then the flow and the link spent, the
    /// provider re-checked, the identity linked. With the binding of the flow it consumed, when
    /// it committed one.
    async fn create_confirmed_in(
        &self,
        auth: AuthTxn<'_, Open, NoAccount>,
        found: &FoundLink,
        flow: &PendingFlow,
        address: &NormalizedEmail,
        browser: &BrowserProofs<'_>,
        context: &H::Context,
    ) -> Result<(MailStepConfirmation, Option<BrowserBinding>), Abort<H::Error>> {
        let hints = [
            flow.preferred_username.clone(),
            flow.display_name.clone(),
            address
                .as_str()
                .split_once('@')
                .map(|(local, _)| local.to_owned()),
        ];
        let mut names = usernames(*self.accounts.policy().usernames(), hints);
        let mut auth = auth;
        let held = loop {
            let Some(username) = names.next() else {
                return Err(Abort::Refused(MailStepRejection::TryAgain));
            };
            let new = ProviderAccount {
                username: &username,
                email: address,
                // Proven: the address's mailbox confirmed it.
                evidence: ProviderEvidence::Authoritative,
                display_name: flow.display_name.as_deref(),
            };
            match self
                .accounts
                .create_from_provider_in(auth, new, context)
                .await?
            {
                ProviderCreated::Held(held) => break held,
                ProviderCreated::UsernameTaken(back) => auth = back,
                ProviderCreated::EmailTaken(_) => {
                    // Taken since the look-up: its owner signs in to link.
                    return Ok((
                        MailStepConfirmation::SignInToLink {
                            return_path: flow.return_path.clone(),
                        },
                        None,
                    ));
                }
            }
        };
        let held = held.advance::<Flow>();
        let Some(consumed) = self
            .consume_flow_in(held.auth(), &flow.flow, browser)
            .await?
        else {
            return Err(Abort::Paste);
        };
        let held = held.advance::<Token>();
        if self
            .accounts
            .tokens()
            .consume_link_in(held.auth(), found.clone())
            .await?
            .is_none()
        {
            return Err(Abort::Paste);
        }
        let held = held.advance::<Provider>();
        // Rolled back unless the provider, as locked now, still takes the account.
        let Some(policy) = self.policy_of(held.auth(), flow.provider).await? else {
            return Err(Abort::Refused(MailStepRejection::ProviderUnavailable));
        };
        if !policy.registration_open {
            return Err(Abort::Refused(MailStepRejection::RegistrationClosed));
        }
        if !policy.admits(address) {
            return Err(Abort::Refused(MailStepRejection::DomainNotAllowed));
        }
        let held = held.advance::<Identity>();
        let new = NewIdentity {
            provider: flow.provider,
            namespace: &flow.namespace,
            subject: &flow.subject,
            profile: ProfileSnapshot {
                email: Some(address.as_str()),
                display_name: flow.display_name.as_deref(),
            },
        };
        match self.stores.identities.link_in(held.auth(), new).await? {
            LinkOutcome::Linked(_) => Ok((
                MailStepConfirmation::SignedIn {
                    first_factor: FirstFactor::established(held.account()),
                    return_path: flow.return_path.clone(),
                },
                Some(consumed),
            )),
            LinkOutcome::AlreadyThisAccount(_)
            | LinkOutcome::IdentityTaken
            | LinkOutcome::ProviderSlotTaken => {
                Err(Abort::Refused(MailStepRejection::SignInWithProviderAgain))
            }
        }
    }

    /// Consumes the live flow `flow_hash` in one of `browser`'s cookies: the binding of the one
    /// it consumed.
    pub(super) async fn consume_flow_in<S: crate::stage::Holder>(
        &self,
        auth: &AuthTxn<'_, Flow, S>,
        flow_hash: &FlowHash,
        browser: &BrowserProofs<'_>,
    ) -> Result<Option<BrowserBinding>, ExternalFlowError<H::Error>> {
        for binding in browser.bindings() {
            if let Some(flow) = self
                .stores
                .flows
                .consume_pending_in(auth, flow_hash, &binding)
                .await?
            {
                return Ok(Some(flow.binding));
            }
        }
        Ok(None)
    }

    /// The product's provider `provider`, locked shared and read again; `None` when gone or off.
    pub(super) async fn policy_of<S: crate::stage::Holder>(
        &self,
        auth: &AuthTxn<'_, Provider, S>,
        provider: crate::external::store::ProviderId,
    ) -> Result<Option<super::ProviderPolicy>, ExternalFlowError<H::Error>> {
        let policy = self
            .accounts
            .hooks()
            .lock_provider_in(auth.transaction(), provider)
            .await
            .map_err(ExternalFlowError::Hook)?;
        Ok(policy.filter(|policy| policy.enabled))
    }
}

/// One a minute and three a day, for the identity and for the address each.
fn step_allowance<E>() -> Result<Allowance, Abort<E>> {
    Allowance::new(&[
        AllowanceWindow::new(AllowanceCount::new::<1>(), CooldownPeriod::secs::<60>()),
        AllowanceWindow::new(AllowanceCount::new::<3>(), CooldownPeriod::secs::<86_400>()),
    ])
    .map_err(|error| Abort::Failed(ExternalFlowError::Cooldowns(error)))
}

/// The allowance subject of the flow's identity (its namespace and subject).
fn identity_subject(flow: &PendingFlow) -> VerificationSubject {
    let mut hasher = Sha256Hasher::new();
    // Framed fields: no two (namespace, subject) pairs share an allowance.
    hasher
        .update(b"com.astercosm.forge.external_auth/mail-step-identity/v1")
        .update_framed(flow.namespace.as_str().as_bytes())
        .update_framed(flow.subject.as_str().as_bytes());
    VerificationSubject::flow(&hasher.finalize())
}

/// The token subject of the pending flow `flow_hash`.
fn flow_subject(flow_hash: &FlowHash) -> VerificationSubject {
    let mut hasher = Sha256Hasher::new();
    hasher
        .update(b"com.astercosm.forge.external_auth/mail-step-flow/v1")
        .update_framed(flow_hash.as_str().as_bytes());
    VerificationSubject::flow(&hasher.finalize())
}

/// The external account a mail names: its login, else its id.
fn external_account(flow: &PendingFlow) -> &str {
    flow.preferred_username
        .as_deref()
        .unwrap_or_else(|| flow.subject.as_str())
}

const fn mail_step_outcome(answer: MailStepRequest) -> &'static str {
    match answer {
        MailStepRequest::Sent => "sent",
        MailStepRequest::Limited { .. } => "limited",
        MailStepRequest::StartAgain => "start_again",
        MailStepRequest::InvalidAddress => "invalid_address",
        MailStepRequest::Refused(MailStepRejection::DomainNotAllowed) => "domain_not_allowed",
        MailStepRequest::Refused(MailStepRejection::MailUnavailable) => "mail_unavailable",
        MailStepRequest::Refused(_) => "refused",
    }
}
