//! The link page (K8, design §3.6): a signed-in account links the identity of a pending sign-in
//! started in the same browser. [`ExternalFlows::describe_link`],
//! [`ExternalFlows::complete_link`], [`ExternalFlows::decline_link`].

use crate::accounts::Held;
use crate::sessions::{Recency, SessionLock, SessionProof};
use crate::stage::{Flow, Identity, NoAccount, Open, Provider};
use crate::{AuthConnection, AuthTxn};
use aster_forge_db::transaction::{
    Attempt, with_transaction_effects_retrying, with_transaction_retrying,
};
use aster_forge_mail::MailOutboxWake;
use aster_forge_validation::email::NormalizedEmail;

use super::callback::PendingLink;
use super::start::BrowserProofs;
use super::{ExternalFlowError, ExternalFlows, ExternalHooks};
use crate::cookies::{Answered, CookieHeaders, CookieIntent};
use crate::external::store::ProviderId;
use crate::external::store::flows::{BrowserBinding, FlowHash, PendingFlow};
use crate::external::store::identities::link::{LinkOutcome, NewIdentity, ProfileSnapshot};
use crate::flows::IdentityAudit;

/// What the link page shows: nothing preselected (m18, m19).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkDescription {
    /// The provider of the identity.
    pub provider: ProviderId,
    /// The external account: its login, else its id.
    pub external_account: String,
    /// Its address, only when the provider reported it verified, and whether another account
    /// here has it.
    pub email: ReportedAddress,
}

/// The identity's address on the link page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReportedAddress {
    /// The provider reported no verified address.
    None,
    /// A verified address no other account here has: the linking account's own, nobody's, or one
    /// that isn't a valid address (no account can have it).
    NoOtherAccount(String),
    /// A verified address another account here has: the page says so and lets the user go on.
    AnotherAccount(String),
}

/// Why the link page links nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotLinked {
    /// The identity is linked to another account.
    IdentityTaken,
    /// The account already has an identity of this provider.
    ProviderSlotTaken,
    /// The provider is gone or off.
    ProviderUnavailable,
    /// The identity's address, or the account's own, is outside the provider's domain list.
    DomainNotAllowed,
    /// The pending sign-in is gone or expired: "start again".
    Expired,
}

/// What [`ExternalFlows::complete_link`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum LinkCompletion {
    /// Linked: the account got a notice of the new way to sign in.
    Linked,
    /// The identity is linked to this account already (the answer to a request repeated after
    /// a lost response, G2). Nothing written.
    AlreadyLinked,
    /// The sign-in is older than 10 minutes, or the session ended, or the account may no longer
    /// sign in (disabled, awaiting activation or a claim: the sign-in admission): confirm who you
    /// are, then again. Nothing written.
    SignInAgain,
    /// Not linked, with the reason. Nothing written.
    NotLinked(NotLinked),
}

/// Why a link's transaction rolls back.
enum Abort<E> {
    Failed(ExternalFlowError<E>),
    NotLinked(NotLinked),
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

impl<E> From<crate::accounts::AccountStoreError> for Abort<E> {
    fn from(error: crate::accounts::AccountStoreError) -> Self {
        Self::Failed(ExternalFlowError::Accounts(error))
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
            Self::Failed(_) => "the link failed",
            Self::NotLinked(_) => "the identity was not linked",
        })
    }
}

impl<H: ExternalHooks> ExternalFlows<H> {
    /// What the link page shows for the pending sign-in `link` started in this browser, to the
    /// account of the live session `by`; `None` when the session ended or the flow is gone,
    /// expired or another browser's ("start again"). Writes nothing.
    ///
    /// # Errors
    ///
    /// A store's error.
    pub async fn describe_link(
        &self,
        by: &SessionProof,
        link: &PendingLink,
        cookies: CookieHeaders<'_>,
    ) -> Result<Option<LinkDescription>, ExternalFlowError<H::Error>> {
        let browser = &BrowserProofs::read(cookies);
        let flow_hash = FlowHash::of(link.as_str());
        let accounts = self.accounts.account_store();
        let hooks = self.accounts.hooks();
        let found = with_transaction_retrying(
            &AuthConnection::new(self.accounts.db()),
            &self.retry,
            |Attempt { txn, .. }| {
                let flow_hash = &flow_hash;
                Box::pin(async move {
                    let SessionLock::Held(held) =
                        accounts.lock_session(txn, by, Recency::Any).await?
                    else {
                        return Ok(None);
                    };
                    let own = held.held().account().email().to_owned();
                    let held = held.into_held().advance::<Flow>();
                    let flow = self.live_flow_in(held.auth(), flow_hash, browser).await?;
                    Ok::<_, ExternalFlowError<H::Error>>(flow.map(|flow| (flow, own)))
                })
            },
            |error: &ExternalFlowError<H::Error>| {
                error.is_retryable(|hook| hooks.is_retryable(hook))
            },
        )
        .await?;
        let Some((flow, own)) = found else {
            return Ok(None);
        };
        let email = match flow.provider_email {
            None => ReportedAddress::None,
            Some(reported) => {
                let another = match NormalizedEmail::parse(&reported) {
                    Ok(email) if email.as_str() != own => accounts
                        .find_by_email_in(self.accounts.db(), &email)
                        .await?
                        .is_some(),
                    _ => false,
                };
                if another {
                    ReportedAddress::AnotherAccount(reported)
                } else {
                    ReportedAddress::NoOtherAccount(reported)
                }
            }
        };
        Ok(Some(LinkDescription {
            provider: flow.provider,
            external_account: flow
                .preferred_username
                .clone()
                .unwrap_or_else(|| flow.subject.as_str().to_owned()),
            email,
        }))
    }

    /// Links the identity of the pending sign-in `link` (this browser, live) to the account of the
    /// session `by`, signed in within 10 minutes (D3), under the provider's lock (off, or its
    /// address outside the domain list: not linked); the flow is spent, the account gets a notice
    /// of the new way to sign in, the link is audited. Repeated after a lost response, it answers
    /// [`LinkCompletion::AlreadyLinked`] (G2). Every other answer writes nothing.
    ///
    /// # Errors
    ///
    /// A store's or a hook's error.
    pub async fn complete_link(
        &self,
        by: &SessionProof,
        link: &PendingLink,
        cookies: CookieHeaders<'_>,
        context: &H::Context,
    ) -> Result<Answered<LinkCompletion>, ExternalFlowError<H::Error>> {
        let browser = &BrowserProofs::read(cookies);
        let flow_hash = FlowHash::of(link.as_str());
        let hooks = self.accounts.hooks();
        let linked = with_transaction_effects_retrying(
            &AuthConnection::new(self.accounts.db()),
            &self.retry,
            || MailOutboxWake::new(self.accounts.mail_wakeup().clone()),
            |Attempt { txn, effects, .. }| {
                Box::pin(self.link_in(txn, by, &flow_hash, browser, context, effects))
            },
            |abort: &Abort<H::Error>| match abort {
                Abort::Failed(error) => error.is_retryable(|hook| hooks.is_retryable(hook)),
                Abort::NotLinked(_) => false,
            },
        )
        .await;
        // The cookie clears when the flow is consumed (by the committed link, from its own row) or
        // over; a rolled-back refusal leaves the flow live, and its cookie.
        let (answer, cookies) = match linked {
            Ok(Some(consumed)) => (LinkCompletion::Linked, browser.clear_of(&consumed)),
            Ok(None) => (LinkCompletion::SignInAgain, None),
            Err(Abort::NotLinked(NotLinked::Expired)) => (
                self.already_linked(by, &flow_hash, browser).await?,
                self.clear_ended(&flow_hash, browser).await?,
            ),
            Err(Abort::NotLinked(why)) => (LinkCompletion::NotLinked(why), None),
            Err(Abort::Failed(error)) => return Err(error),
        };
        Ok(Answered::new(answer, cookies.into_iter().collect()))
    }

    /// The link's transaction: the binding of the flow it consumed, linked; `None` for "sign in
    /// again" (the session, not the flow).
    async fn link_in(
        &self,
        auth: AuthTxn<'_, Open, NoAccount>,
        by: &SessionProof,
        flow_hash: &FlowHash,
        browser: &BrowserProofs<'_>,
        context: &H::Context,
        wake: &mut MailOutboxWake,
    ) -> Result<Option<BrowserBinding>, Abort<H::Error>> {
        let SessionLock::Held(held) = self
            .accounts
            .account_store()
            .lock_session(auth, by, Recency::Recent)
            .await?
        else {
            return Ok(None);
        };
        // The sign-in admission: `lock_session` holds only an account that may sign in
        // (active, not awaiting activation or a claim) at its current session version.
        let held = held.into_held();
        let held = held.advance::<Flow>();
        let Some(flow) = self.live_flow_in(held.auth(), flow_hash, browser).await? else {
            return Err(Abort::NotLinked(NotLinked::Expired));
        };
        let Some(consumed) = self
            .consume_flow_in(held.auth(), flow_hash, browser)
            .await?
        else {
            return Err(Abort::NotLinked(NotLinked::Expired));
        };
        let held = held.advance::<Provider>();
        let Some(policy) = self.policy_of(held.auth(), flow.provider).await? else {
            return Err(Abort::NotLinked(NotLinked::ProviderUnavailable));
        };
        let address = flow
            .provider_email
            .as_deref()
            .and_then(|email| NormalizedEmail::parse(email).ok());
        // The provider's address and the account's own: a domain list admits both (Drive's rule).
        let own = NormalizedEmail::parse(held.account().email()).ok();
        if address
            .iter()
            .chain(own.iter())
            .any(|email| !policy.admits(email))
        {
            return Err(Abort::NotLinked(NotLinked::DomainNotAllowed));
        }
        let held = held.advance::<Identity>();
        self.link_identity_in(&held, &flow).await?;
        let external = flow
            .preferred_username
            .as_deref()
            .unwrap_or_else(|| flow.subject.as_str());
        let identity = IdentityAudit::new(
            flow.provider,
            flow.namespace.as_str(),
            flow.subject.as_str(),
        );
        self.accounts
            .identity_linked_in(
                &held,
                &policy.display_name,
                external,
                identity,
                context,
                wake,
            )
            .await?;
        Ok(Some(consumed))
    }

    /// Writes the identity of `flow` to the held account.
    async fn link_identity_in(
        &self,
        held: &Held<'_, Identity>,
        flow: &PendingFlow,
    ) -> Result<(), Abort<H::Error>> {
        let new = NewIdentity {
            provider: flow.provider,
            namespace: &flow.namespace,
            subject: &flow.subject,
            profile: ProfileSnapshot {
                email: flow.provider_email.as_deref(),
                display_name: flow.display_name.as_deref(),
            },
        };
        match self.stores.identities.link_in(held.auth(), new).await? {
            LinkOutcome::Linked(_) => Ok(()),
            LinkOutcome::AlreadyThisAccount(_) => Err(Abort::NotLinked(NotLinked::Expired)),
            LinkOutcome::IdentityTaken => Err(Abort::NotLinked(NotLinked::IdentityTaken)),
            LinkOutcome::ProviderSlotTaken => Err(Abort::NotLinked(NotLinked::ProviderSlotTaken)),
        }
    }

    /// The answer when the flow is gone: [`LinkCompletion::AlreadyLinked`] when its identity is
    /// linked to the session's account (a request repeated after a lost response), else
    /// "expired".
    async fn already_linked(
        &self,
        by: &SessionProof,
        flow_hash: &FlowHash,
        browser: &BrowserProofs<'_>,
    ) -> Result<LinkCompletion, ExternalFlowError<H::Error>> {
        for binding in browser.bindings() {
            if let Some(flow) = self.stores.flows.find_pending(flow_hash, &binding).await? {
                let linked = self
                    .stores
                    .identities
                    .find(&flow.namespace, &flow.subject)
                    .await?
                    .is_some_and(|identity| identity.account == by.account());
                return Ok(if linked {
                    LinkCompletion::AlreadyLinked
                } else {
                    LinkCompletion::NotLinked(NotLinked::Expired)
                });
            }
        }
        Ok(LinkCompletion::NotLinked(NotLinked::Expired))
    }

    /// Declines the pending sign-in `link` started in this browser: the flow is spent, so nothing
    /// links it later. Nothing for a flow that is gone.
    ///
    /// # Errors
    ///
    /// A store's error.
    pub async fn decline_link(
        &self,
        link: &PendingLink,
        cookies: CookieHeaders<'_>,
    ) -> Result<Answered<()>, ExternalFlowError<H::Error>> {
        let browser = &BrowserProofs::read(cookies);
        let flow_hash = FlowHash::of(link.as_str());
        let hooks = self.accounts.hooks();
        let consumed = with_transaction_retrying(
            &AuthConnection::new(self.accounts.db()),
            &self.retry,
            |Attempt { txn, .. }| {
                let flow_hash = &flow_hash;
                Box::pin(async move {
                    self.consume_flow_in(&txn.advance::<Flow>(), flow_hash, browser)
                        .await
                })
            },
            |error: &ExternalFlowError<H::Error>| {
                error.is_retryable(|hook| hooks.is_retryable(hook))
            },
        )
        .await?;
        // Consumed now: the binding from its own row. Nothing consumed: clear it if it is over.
        let cookies = match consumed {
            Some(binding) => browser.clear_of(&binding),
            None => self.clear_ended(&flow_hash, browser).await?,
        };
        Ok(Answered::new((), cookies.into_iter().collect()))
    }

    /// The intent that clears the cookie of `browser` bound to the pending flow `flow_hash` when
    /// nothing live is bound to it any more, by a plain read: only for an answer that committed
    /// nothing, so a failed read loses nothing written.
    pub(super) async fn clear_ended(
        &self,
        flow_hash: &FlowHash,
        browser: &BrowserProofs<'_>,
    ) -> Result<Option<CookieIntent>, ExternalFlowError<H::Error>> {
        for binding in browser.bindings() {
            if self
                .stores
                .flows
                .pending_cookie_spent(flow_hash, &binding)
                .await?
            {
                return Ok(browser.clear_of(&binding));
            }
        }
        Ok(None)
    }

    /// The live flow `flow_hash` in one of `browser`'s cookies, locked.
    pub(super) async fn live_flow_in<S: crate::stage::Holder>(
        &self,
        auth: &AuthTxn<'_, Flow, S>,
        flow_hash: &FlowHash,
        browser: &BrowserProofs<'_>,
    ) -> Result<Option<PendingFlow>, ExternalFlowError<H::Error>> {
        for binding in browser.bindings() {
            if let Some(flow) = self
                .stores
                .flows
                .lock_pending_in(auth, flow_hash, &binding)
                .await?
            {
                return Ok(Some(flow));
            }
        }
        Ok(None)
    }
}
