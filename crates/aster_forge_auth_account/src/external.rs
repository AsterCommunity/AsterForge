//! External sign-in account flows on top of the provider drivers.
//!
//! `aster_forge_external_auth` drivers talk to providers (authorization URL,
//! code exchange, profile). This kernel owns what happens around them: the
//! single-use, browser-bound sign-in flow; resolving the provider identity to
//! an account; the email-verification and password-link sub-flows; and the
//! link that waits for the account's full authentication. The product calls
//! the driver itself between [`ExternalAccountFlows::begin_callback`] and
//! [`ExternalAccountFlows::finish_callback`], so this crate does no provider
//! I/O.
//!
//! # Resolution rules
//!
//! 1. An identity already linked signs its account in.
//! 2. A provider-verified email that a local account has confirmed: with the
//!    provider's auto-link policy, a **pending link** to that account, which
//!    completes only inside the account's full authentication (including its
//!    MFA) through [`ExternalAccountFlows::complete_pending_link`]; without
//!    it, email verification or a password link.
//! 3. A provider-verified email nobody owns: with auto-provisioning, a new
//!    account (the product creates it) linked to the identity.
//! 4. Anything else (no email, an unverified email, provisioning refused):
//!    a pending flow for email verification or a password link.
//!
//! The kernel never links an existing account on the strength of a mailed
//! code alone: verifying an address another account owns yields a pending
//! link, never a session or a link by itself.

use std::sync::Arc;
use std::time::Duration;

use aster_forge_auth::{
    Clock, CredentialAccount, CredentialAttempt, CredentialOutcome, CredentialRejection,
    CredentialVerifier, SystemClock,
};
use aster_forge_db::external_auth::{
    ExternalAuthFlowStore, ExternalAuthStoreError, IdentityRecord, LoginFlowRecord,
    MAX_EXTERNAL_AUTH_IDENTITY_PART_LEN, MAX_EXTERNAL_AUTH_URL_LEN, PendingFlowRecord,
    identity_hash,
};
use aster_forge_db::transaction::with_transaction;
use aster_forge_db::verification::{
    CooldownDecision, MAX_VERIFICATION_DURATION, VerificationPurpose, VerificationStore,
    VerificationSubject, VerificationTarget,
};
use aster_forge_external_auth::{
    ExternalAuthAuthorizationStart, ExternalAuthCallback, ExternalAuthProfile,
};
use chrono::{DateTime, Utc};
use sea_orm::{DatabaseConnection, DatabaseTransaction};

use crate::error::TxError;
use crate::{AccountMail, AccountPorts, FlowError, InvalidPolicy};

/// Verification purpose of external-auth email verification links.
pub const EXTERNAL_EMAIL_VERIFICATION: VerificationPurpose =
    VerificationPurpose::new("external.email_verification");

/// Random bytes in browser binding secrets and flow tokens (256 bits).
const SECRET_BYTES: usize = 32;

/// The product side of external sign-in, on top of [`AccountPorts`].
#[async_trait::async_trait]
pub trait ExternalAccountPorts: AccountPorts {
    /// Creates an account for a provider identity whose address is verified
    /// (by the provider or by mail), in the flow's transaction. `None` when
    /// the product refuses (registration closed, policy); nothing is linked
    /// then. The product picks the username and the account's initial state.
    async fn provision_account(
        &self,
        txn: &DatabaseTransaction,
        request: &ProvisionRequest<'_>,
    ) -> Result<Option<Self::AccountId>, Self::Error>;

    /// The product's canonical login identifier (as for local sign-in), or
    /// `None` when malformed.
    fn normalize_login_identifier(&self, identifier: &str) -> Option<String>;

    /// The account and local password hash for a canonical login identifier.
    async fn find_credentials(
        &self,
        db: &DatabaseConnection,
        canonical_identifier: &str,
    ) -> Result<Option<CredentialRecord<Self::AccountId>>, Self::Error>;
}

/// What [`ExternalAccountPorts::provision_account`] creates an account from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProvisionRequest<'a> {
    /// The provider the identity signed in with.
    pub provider_key: &'a str,
    /// The verified address, normalized.
    pub email: &'a str,
    /// The provider's display name.
    pub display_name: Option<&'a str>,
    /// The provider's preferred username, a hint for the product's own rules.
    pub preferred_username: Option<&'a str>,
}

/// An account's local credentials, for the password link.
#[derive(Clone)]
pub struct CredentialRecord<Id> {
    /// The account.
    pub id: Id,
    /// Its local password hash; `None` for accounts without one.
    pub password_hash: Option<String>,
}

impl<Id: Send> CredentialAccount for CredentialRecord<Id> {
    fn password_hash(&self) -> Option<&str> {
        self.password_hash.as_deref()
    }
}

/// The provider's current policy, read by the product from its provider
/// configuration at every step (a change mid-flow applies immediately).
#[derive(Debug, Clone, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "four independent provider toggles that products store and edit one by one"
)]
pub struct ExternalProviderPolicy {
    /// The provider's stable key.
    pub key: String,
    /// Whether it accepts sign-ins.
    pub enabled: bool,
    /// Create accounts for verified addresses nobody owns.
    pub auto_provision: bool,
    /// Offer a pending link to the account that confirmed the provider's
    /// verified address.
    pub auto_link_verified_email: bool,
    /// Refuse identities without a provider-verified address.
    pub require_email_verified: bool,
    /// Lowercase domains allowed to sign in or link; empty allows all.
    pub allowed_domains: Vec<String>,
}

impl ExternalProviderPolicy {
    /// Whether a pending flow may continue under this (current) policy: with
    /// `require_email_verified` or an allowed-domain list, the flow must
    /// carry a provider-verified address in an allowed domain. Without it, a
    /// link created now would be refused at the identity's next sign-in.
    fn refuses_evidence(&self, flow: &PendingFlowRecord) -> Option<ExternalRejection> {
        if !self.require_email_verified && self.allowed_domains.is_empty() {
            return None;
        }
        match flow.provider_email.as_deref() {
            None if self.require_email_verified => Some(ExternalRejection::EmailRequired),
            None => Some(ExternalRejection::DomainNotAllowed),
            Some(email) if !self.domain_allowed(email) => Some(ExternalRejection::DomainNotAllowed),
            Some(_) => None,
        }
    }

    fn domain_allowed(&self, email: &str) -> bool {
        self.allowed_domains.is_empty()
            || email.rsplit_once('@').is_some_and(|(_, domain)| {
                self.allowed_domains
                    .iter()
                    .any(|allowed| allowed.eq_ignore_ascii_case(domain))
            })
    }
}

/// Lifetimes and cooldown of the external flows; each between one second and
/// 30 days.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExternalFlowPolicy {
    /// How long a started sign-in waits for its callback.
    pub login_flow_ttl: Duration,
    /// How long a pending flow (verification, password link, pending link)
    /// lives.
    pub pending_flow_ttl: Duration,
    /// How long an email-verification link stays valid.
    pub email_verification_ttl: Duration,
    /// Cooldown between verification mails to one address.
    pub email_verification_cooldown: Duration,
}

impl Default for ExternalFlowPolicy {
    /// 5-minute sign-in, 30-minute pending flow and link, 60-second cooldown.
    fn default() -> Self {
        Self {
            login_flow_ttl: Duration::from_mins(5),
            pending_flow_ttl: Duration::from_mins(30),
            email_verification_ttl: Duration::from_mins(30),
            email_verification_cooldown: Duration::from_mins(1),
        }
    }
}

impl ExternalFlowPolicy {
    fn validate(&self) -> Result<(), InvalidPolicy> {
        for (field, duration) in [
            ("login_flow_ttl", self.login_flow_ttl),
            ("pending_flow_ttl", self.pending_flow_ttl),
            ("email_verification_ttl", self.email_verification_ttl),
            (
                "email_verification_cooldown",
                self.email_verification_cooldown,
            ),
        ] {
            if duration < Duration::from_secs(1) || duration > MAX_VERIFICATION_DURATION {
                return Err(InvalidPolicy { field });
            }
        }
        Ok(())
    }
}

/// Why an external step was refused. Every variant is about the external
/// identity or the flow, never about whether a local account exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ExternalRejection {
    /// The provider is disabled, or not the one the flow started with.
    ProviderUnavailable,
    /// The flow or link is unknown, expired, used, or from another browser.
    FlowInvalid,
    /// The provider requires a verified address and supplied none (at the
    /// callback, or for a flow that started before the requirement).
    EmailRequired,
    /// The address's domain is not allowed for this provider.
    DomainNotAllowed,
    /// The submitted address is not a valid email address.
    InvalidEmail,
    /// The product refused to create an account for the verified address.
    RegistrationClosed,
    /// The identity is linked to another account.
    IdentityLinkedElsewhere,
    /// The account to link is missing or inactive.
    AccountUnavailable,
    /// The account no longer has the confirmed address the link was tied to.
    EmailNoLongerOwned,
    /// The completing account is not the one the link was offered to.
    LinkAccountMismatch,
}

/// A secret handed to the browser once (binding cookie or flow token).
/// `Debug` hides it.
#[derive(Clone, PartialEq, Eq)]
pub struct BrowserSecret(String);

impl BrowserSecret {
    /// The secret.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for BrowserSecret {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("BrowserSecret(..)")
    }
}

/// A started sign-in.
#[derive(Debug)]
#[must_use]
pub struct LoginStarted {
    /// Where to redirect the browser.
    pub authorization_url: String,
    /// The provider's `state`; the product may name the binding cookie after
    /// it.
    pub state: String,
    /// The binding secret to set as a short-lived, `HttpOnly` cookie and
    /// present again at the callback and every later step.
    pub browser_secret: BrowserSecret,
    /// The cookie's lifetime: the login TTL plus the pending-flow TTL, long
    /// enough for a pending flow created at the last moment of this sign-in
    /// (verification, password link, pending link), which uses the same
    /// binding. The server-side sign-in flow itself still expires after the
    /// login TTL.
    pub max_age: Duration,
}

/// A consumed sign-in, ready for the driver's code exchange.
#[derive(Debug)]
#[must_use]
pub struct LoginCallback {
    flow: LoginFlowRecord,
}

impl LoginCallback {
    /// The provider the flow started with; a per-provider callback route must
    /// match it.
    #[must_use]
    pub fn provider_key(&self) -> &str {
        &self.flow.provider_key
    }

    /// The return path stored at the start.
    #[must_use]
    pub fn return_path(&self) -> &str {
        &self.flow.return_path
    }

    /// The driver input for exchanging `code`.
    #[must_use]
    pub fn driver_callback(&self, code: String) -> ExternalAuthCallback {
        ExternalAuthCallback {
            code,
            nonce: self.flow.nonce.clone(),
            pkce_verifier: self.flow.pkce_verifier.clone(),
            redirect_uri: self.flow.redirect_uri.clone(),
        }
    }
}

/// A link waiting for the account's full authentication. Opaque; carries no
/// secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingLink {
    flow_hash: String,
}

impl PendingLink {
    /// An opaque id to keep across requests (for example while the account
    /// completes MFA). It is not a secret: completing also requires the
    /// browser binding, and only the account the link was offered to.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.flow_hash
    }

    /// Restores a pending link from [`id`](Self::id).
    #[must_use]
    pub const fn from_id(id: String) -> Self {
        Self { flow_hash: id }
    }
}

/// Result of a sign-in step.
#[derive(Debug)]
#[must_use]
pub enum ExternalSignIn<Id> {
    /// The identity's account signs in (after the product's state checks and
    /// MFA).
    SignedIn {
        /// The account.
        account: Id,
        /// Whether this step created the account.
        provisioned: bool,
        /// Where to go next.
        return_path: String,
    },
    /// The identity may link to `account`, but only inside that account's
    /// full authentication (password or session plus MFA); then call
    /// [`ExternalAccountFlows::complete_pending_link`].
    LinkPending {
        /// The account to authenticate.
        account: Id,
        /// The link to complete.
        pending: PendingLink,
        /// Where to go next.
        return_path: String,
    },
    /// The identity needs email verification or a password link; hand the
    /// flow token to the browser.
    VerificationRequired {
        /// The flow token for the next step.
        flow_token: BrowserSecret,
        /// Where to go next.
        return_path: String,
    },
    /// The step was refused.
    Rejected(ExternalRejection),
}

/// Result of a password link.
#[derive(Debug)]
#[must_use]
pub enum PasswordLink<Id> {
    /// The password matched: authenticate the account fully (state checks,
    /// MFA), then complete the link.
    LinkPending {
        /// The account.
        account: Id,
        /// The link to complete.
        pending: PendingLink,
        /// Where to go next.
        return_path: String,
    },
    /// The credentials were rejected; one response for every reason.
    InvalidCredentials(CredentialRejection),
    /// The login backoff refused the attempt: `429`.
    Backoff {
        /// Whole seconds until the next attempt.
        retry_after_seconds: u64,
    },
    /// The flow was refused.
    Rejected(ExternalRejection),
}

/// A completed link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkedIdentity {
    /// The identity's stable id.
    pub identity_hash: String,
    /// Whether this call created the link (false when it already existed).
    pub created: bool,
}

/// The external sign-in kernel. Construct one at startup; share clones.
pub struct ExternalAccountFlows<P: ExternalAccountPorts, C: Clock = SystemClock> {
    inner: Arc<Inner<P, C>>,
}

impl<P: ExternalAccountPorts, C: Clock> Clone for ExternalAccountFlows<P, C> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<P: ExternalAccountPorts, C: Clock> std::fmt::Debug for ExternalAccountFlows<P, C> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ExternalAccountFlows")
            .field("policy", &self.inner.policy)
            .finish_non_exhaustive()
    }
}

struct Inner<P, C> {
    db: DatabaseConnection,
    ports: P,
    flows: ExternalAuthFlowStore,
    tokens: VerificationStore,
    credentials: CredentialVerifier<C>,
    policy: ExternalFlowPolicy,
    clock: Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>,
}

type Tx<P, R> = TxError<<P as AccountPorts>::Error, R>;

impl<E, R> From<ExternalAuthStoreError> for TxError<E, R> {
    fn from(error: ExternalAuthStoreError) -> Self {
        Self::Flow(FlowError::from(error))
    }
}

impl<E> From<ExternalAuthStoreError> for FlowError<E> {
    fn from(error: ExternalAuthStoreError) -> Self {
        match error {
            ExternalAuthStoreError::Database(error) => Self::Database(error),
            other => Self::ExternalStore(other),
        }
    }
}

impl<P: ExternalAccountPorts, C: Clock> ExternalAccountFlows<P, C> {
    /// A kernel over the product's writer connection, ports and the shared
    /// credential verifier (the same one local sign-in uses), with the system
    /// clock.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidPolicy`] naming a duration outside one second to 30
    /// days.
    pub fn new(
        db: DatabaseConnection,
        ports: P,
        credentials: CredentialVerifier<C>,
        policy: ExternalFlowPolicy,
    ) -> Result<Self, InvalidPolicy> {
        Self::with_clock(db, ports, credentials, policy, Utc::now)
    }

    /// As [`new`](Self::new) with an injected clock, for tests.
    ///
    /// # Errors
    ///
    /// As [`new`](Self::new).
    pub fn with_clock(
        db: DatabaseConnection,
        ports: P,
        credentials: CredentialVerifier<C>,
        policy: ExternalFlowPolicy,
        clock: impl Fn() -> DateTime<Utc> + Send + Sync + 'static,
    ) -> Result<Self, InvalidPolicy> {
        policy.validate()?;
        Ok(Self {
            inner: Arc::new(Inner {
                db,
                ports,
                flows: ExternalAuthFlowStore::new(),
                tokens: VerificationStore::new(),
                credentials,
                policy,
                clock: Arc::new(clock),
            }),
        })
    }

    /// The product's ports.
    #[must_use]
    pub fn ports(&self) -> &P {
        &self.inner.ports
    }

    fn now(&self) -> DateTime<Utc> {
        (self.inner.clock)()
    }

    /// Records a sign-in the driver started for `provider`
    /// (`driver.start_authorization`) and returns the browser binding.
    /// `return_path` must be an in-app path (`/...`, default `/`); anything
    /// else is rejected as [`ExternalRejection::FlowInvalid`].
    ///
    /// # Errors
    ///
    /// Returns a [`FlowError`].
    pub async fn start_login(
        &self,
        provider: &ExternalProviderPolicy,
        start: ExternalAuthAuthorizationStart,
        redirect_uri: &str,
        return_path: Option<&str>,
    ) -> Result<Result<LoginStarted, ExternalRejection>, FlowError<P::Error>> {
        if !provider.enabled {
            return Ok(Err(ExternalRejection::ProviderUnavailable));
        }
        let Ok(return_path) = aster_forge_external_auth::normalize::normalize_return_path(
            return_path,
            MAX_EXTERNAL_AUTH_URL_LEN,
        ) else {
            return Ok(Err(ExternalRejection::FlowInvalid));
        };
        if redirect_uri.len() > MAX_EXTERNAL_AUTH_URL_LEN || start.state.is_empty() {
            return Ok(Err(ExternalRejection::FlowInvalid));
        }
        let now = self.now();
        let browser_secret = random_secret();
        self.inner
            .flows
            .insert_login_flow(
                &self.inner.db,
                LoginFlowRecord {
                    state_hash: sha256(&start.state),
                    browser_binding_hash: sha256(&browser_secret),
                    provider_key: provider.key.clone(),
                    nonce: start.nonce,
                    pkce_verifier: start.pkce_verifier,
                    redirect_uri: redirect_uri.to_string(),
                    return_path,
                    expires_at: deadline(now, self.inner.policy.login_flow_ttl),
                },
                now,
            )
            .await?;
        Ok(Ok(LoginStarted {
            authorization_url: start.authorization_url,
            state: start.state,
            browser_secret: BrowserSecret(browser_secret),
            // A pending flow can start as late as the end of the sign-in
            // flow and then lives its own TTL.
            max_age: self
                .inner
                .policy
                .login_flow_ttl
                .saturating_add(self.inner.policy.pending_flow_ttl),
        }))
    }

    /// Consumes the sign-in of `state` started by this browser. `None` when
    /// unknown, expired, used, or started by another browser; call the
    /// driver's code exchange only with `Some`.
    ///
    /// # Errors
    ///
    /// Returns a [`FlowError`].
    pub async fn begin_callback(
        &self,
        state: &str,
        browser_secret: &str,
    ) -> Result<Option<LoginCallback>, FlowError<P::Error>> {
        Ok(self
            .inner
            .flows
            .consume_login_flow(
                &self.inner.db,
                &sha256(state),
                &sha256(browser_secret),
                self.now(),
            )
            .await?
            .map(|flow| LoginCallback { flow }))
    }

    /// Resolves the profile the driver returned for `callback` under the
    /// provider's current policy (see the module docs).
    ///
    /// # Errors
    ///
    /// Returns a [`FlowError`].
    pub async fn finish_callback(
        &self,
        provider: &ExternalProviderPolicy,
        callback: LoginCallback,
        profile: &ExternalAuthProfile,
    ) -> Result<ExternalSignIn<P::AccountId>, FlowError<P::Error>> {
        let flow = callback.flow;
        if provider.key != flow.provider_key || !provider.enabled {
            return Ok(ExternalSignIn::Rejected(
                ExternalRejection::ProviderUnavailable,
            ));
        }
        if !identity_fits(profile) {
            return Ok(ExternalSignIn::Rejected(ExternalRejection::FlowInvalid));
        }
        let verified_email = profile
            .email
            .as_deref()
            .filter(|_| profile.email_verified)
            .and_then(|email| aster_forge_validation::email::normalize_email(email).ok());
        if provider.require_email_verified && verified_email.is_none() {
            return Ok(ExternalSignIn::Rejected(ExternalRejection::EmailRequired));
        }
        // With a domain list, only a provider-verified address in an allowed
        // domain is evidence; without it no step of this sign-in could ever
        // complete, so it is refused here rather than at a later step.
        if !provider.allowed_domains.is_empty()
            && !verified_email
                .as_deref()
                .is_some_and(|email| provider.domain_allowed(email))
        {
            return Ok(ExternalSignIn::Rejected(
                ExternalRejection::DomainNotAllowed,
            ));
        }
        let now = self.now();
        let result: Result<ExternalSignIn<P::AccountId>, Tx<P, ExternalRejection>> =
            with_transaction(&self.inner.db, async |txn| {
                let store = &self.inner.flows;
                if let Some(identity) = store
                    .find_identity(txn, &profile.identity_namespace, &profile.subject)
                    .await?
                {
                    if verified_email.is_none() && !provider.allowed_domains.is_empty() {
                        return Err(TxError::Rollback(ExternalRejection::DomainNotAllowed));
                    }
                    let account = self.sign_in_linked(txn, &identity, profile, now).await?;
                    return Ok(ExternalSignIn::SignedIn {
                        account,
                        provisioned: false,
                        return_path: flow.return_path.clone(),
                    });
                }
                if let Some(email) = &verified_email {
                    let owner = self
                        .inner
                        .ports
                        .confirmed_owner(txn, email)
                        .await
                        .map_err(ports_error)?;
                    match owner {
                        Some(owner) if provider.auto_link_verified_email => {
                            let pending = self
                                .offer_verified_link(
                                    txn, &flow, provider, profile, &owner, email, now,
                                )
                                .await?;
                            return Ok(ExternalSignIn::LinkPending {
                                account: owner,
                                pending,
                                return_path: flow.return_path.clone(),
                            });
                        }
                        None if provider.auto_provision => {
                            if let Some(account) = self
                                .provision_and_link(txn, provider, profile, email, now)
                                .await?
                            {
                                return Ok(ExternalSignIn::SignedIn {
                                    account,
                                    provisioned: true,
                                    return_path: flow.return_path.clone(),
                                });
                            }
                        }
                        _ => {}
                    }
                }
                let (flow_token, _) = self
                    .new_pending_flow(
                        txn,
                        &flow,
                        provider,
                        profile,
                        verified_email.as_deref(),
                        now,
                    )
                    .await?;
                Ok(ExternalSignIn::VerificationRequired {
                    flow_token,
                    return_path: flow.return_path.clone(),
                })
            })
            .await;
        finish(result, ExternalSignIn::Rejected)
    }

    /// Signs the linked identity's account in, recording the sign-in only
    /// while the identity is still linked to the account just read: an unlink
    /// or relink committed in between must not sign the old account in.
    async fn sign_in_linked(
        &self,
        txn: &DatabaseTransaction,
        identity: &IdentityRecord,
        profile: &ExternalAuthProfile,
        now: DateTime<Utc>,
    ) -> Result<P::AccountId, Tx<P, ExternalRejection>> {
        let account = parse_account::<P>(&identity.account)?;
        if !self
            .inner
            .flows
            .touch_identity(
                txn,
                &identity.identity_hash,
                &identity.account,
                truncated_to(profile.email.as_deref(), 320).as_deref(),
                truncated(profile.display_name.as_deref()).as_deref(),
                now,
            )
            .await?
        {
            return Err(TxError::Rollback(ExternalRejection::FlowInvalid));
        }
        Ok(account)
    }

    /// A pending flow for an identity whose provider-verified address
    /// `email` the account `owner` has confirmed, offered to that account
    /// only.
    #[expect(
        clippy::too_many_arguments,
        reason = "the transaction, the sign-in being resolved and the offer it becomes"
    )]
    async fn offer_verified_link(
        &self,
        txn: &DatabaseTransaction,
        flow: &LoginFlowRecord,
        provider: &ExternalProviderPolicy,
        profile: &ExternalAuthProfile,
        owner: &P::AccountId,
        email: &str,
        now: DateTime<Utc>,
    ) -> Result<PendingLink, Tx<P, ExternalRejection>> {
        let (_, pending) = self
            .new_pending_flow(txn, flow, provider, profile, Some(email), now)
            .await?;
        let offered = self
            .inner
            .flows
            .set_pending_link(
                txn,
                &pending.flow_hash,
                &account_key::<P>(owner).map_err(TxError::Flow)?,
                Some(email),
                now,
            )
            .await?;
        if !offered {
            return Err(TxError::Rollback(ExternalRejection::FlowInvalid));
        }
        Ok(pending)
    }

    async fn new_pending_flow(
        &self,
        txn: &DatabaseTransaction,
        flow: &LoginFlowRecord,
        provider: &ExternalProviderPolicy,
        profile: &ExternalAuthProfile,
        provider_email: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<(BrowserSecret, PendingLink), ExternalAuthStoreError> {
        let token = random_secret();
        let flow_hash = sha256(&token);
        self.inner
            .flows
            .insert_pending_flow(
                txn,
                PendingFlowRecord {
                    flow_hash: flow_hash.clone(),
                    browser_binding_hash: flow.browser_binding_hash.clone(),
                    provider_key: provider.key.clone(),
                    identity_namespace: profile.identity_namespace.clone(),
                    subject: profile.subject.clone(),
                    email: None,
                    link_account: None,
                    provider_email: provider_email.map(str::to_string),
                    display_name: truncated(profile.display_name.as_deref()),
                    preferred_username: truncated(profile.preferred_username.as_deref()),
                    return_path: flow.return_path.clone(),
                    expires_at: deadline(now, self.inner.policy.pending_flow_ttl),
                },
                now,
            )
            .await?;
        Ok((BrowserSecret(token), PendingLink { flow_hash }))
    }

    /// Provisions an account through the product and links the identity to
    /// it; `None` when the product refused.
    async fn provision_and_link<R>(
        &self,
        txn: &DatabaseTransaction,
        provider: &ExternalProviderPolicy,
        profile: &ExternalAuthProfile,
        email: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<P::AccountId>, Tx<P, R>>
    where
        R: From<ExternalRejection>,
    {
        let Some(account) = self
            .inner
            .ports
            .provision_account(
                txn,
                &ProvisionRequest {
                    provider_key: &provider.key,
                    email,
                    display_name: profile.display_name.as_deref(),
                    preferred_username: profile.preferred_username.as_deref(),
                },
            )
            .await
            .map_err(ports_error)?
        else {
            return Ok(None);
        };
        let account_key = account_key::<P>(&account).map_err(TxError::Flow)?;
        let owner = self
            .inner
            .flows
            .insert_identity(
                txn,
                &IdentityRecord {
                    identity_hash: identity_hash(&profile.identity_namespace, &profile.subject),
                    account: account_key.clone(),
                    provider_key: provider.key.clone(),
                    identity_namespace: profile.identity_namespace.clone(),
                    subject: profile.subject.clone(),
                    email_snapshot: Some(email.to_string()),
                    display_name_snapshot: truncated(profile.display_name.as_deref()),
                    created_at: now,
                    last_login_at: Some(now),
                },
            )
            .await?;
        if owner != account_key {
            return Err(TxError::Rollback(
                ExternalRejection::IdentityLinkedElsewhere.into(),
            ));
        }
        Ok(Some(account))
    }

    /// Sends a verification link for `email` to prove the address for the
    /// pending flow `flow_token`. The response is the same for every address
    /// (registered or not, cooling down or not): nothing here depends on
    /// accounts, and a running cooldown on the address sends nothing.
    ///
    /// # Errors
    ///
    /// Returns a [`FlowError`].
    pub async fn request_email_verification(
        &self,
        provider: &ExternalProviderPolicy,
        flow_token: &str,
        browser_secret: &str,
        email: &str,
    ) -> Result<Result<(), ExternalRejection>, FlowError<P::Error>> {
        let Ok(email) = aster_forge_validation::email::normalize_email(email) else {
            return Ok(Err(ExternalRejection::InvalidEmail));
        };
        let now = self.now();
        let Some(flow) = self
            .inner
            .flows
            .find_pending_flow(
                &self.inner.db,
                &sha256(flow_token),
                &sha256(browser_secret),
                now,
                false,
            )
            .await?
        else {
            return Ok(Err(ExternalRejection::FlowInvalid));
        };
        if flow.provider_key != provider.key || !provider.enabled {
            return Ok(Err(ExternalRejection::ProviderUnavailable));
        }
        if let Some(rejection) = provider.refuses_evidence(&flow) {
            return Ok(Err(rejection));
        }
        if !provider.domain_allowed(&email) {
            return Ok(Err(ExternalRejection::DomainNotAllowed));
        }
        let result: Result<(), Tx<P, ExternalRejection>> =
            with_transaction(&self.inner.db, async |txn| {
                if let CooldownDecision::CoolingDown { .. } = self
                    .inner
                    .tokens
                    .try_start_cooldown(
                        txn,
                        EXTERNAL_EMAIL_VERIFICATION,
                        &email,
                        self.inner.policy.email_verification_cooldown,
                        now,
                    )
                    .await?
                {
                    return Ok(());
                }
                // The link never outlives the flow it completes.
                let Some(ttl) = (flow.expires_at - now)
                    .to_std()
                    .ok()
                    .map(|remaining| remaining.min(self.inner.policy.email_verification_ttl))
                    .filter(|ttl| *ttl >= Duration::from_secs(1))
                else {
                    return Err(TxError::Rollback(ExternalRejection::FlowInvalid));
                };
                let subject = VerificationSubject::new(flow.flow_hash.clone())?;
                let target = VerificationTarget::new(email.clone())?;
                let issued = self
                    .inner
                    .tokens
                    .issue_link(
                        txn,
                        EXTERNAL_EMAIL_VERIFICATION,
                        &subject,
                        Some(&target),
                        ttl,
                        now,
                    )
                    .await?;
                self.inner
                    .ports
                    .enqueue_mail(
                        txn,
                        AccountMail::ExternalEmailVerification {
                            to: &email,
                            secret: issued.secret(),
                            provider_key: &provider.key,
                        },
                    )
                    .await
                    .map_err(ports_error)
            })
            .await;
        finish(result.map(Ok), Err)
    }

    /// Confirms an email-verification link from the browser that started the
    /// flow. The address comes only from the link's record. If an account has
    /// confirmed it, the result is a pending link to that account (never a
    /// link or session by the mail alone); otherwise the product may
    /// provision an account, which is then linked.
    ///
    /// # Errors
    ///
    /// Returns a [`FlowError`].
    pub async fn confirm_email_verification(
        &self,
        provider: &ExternalProviderPolicy,
        secret: &str,
        browser_secret: &str,
    ) -> Result<ExternalSignIn<P::AccountId>, FlowError<P::Error>> {
        let now = self.now();
        let Some(link) = self
            .inner
            .tokens
            .find_link(&self.inner.db, EXTERNAL_EMAIL_VERIFICATION, secret, now)
            .await?
        else {
            return Ok(ExternalSignIn::Rejected(ExternalRejection::FlowInvalid));
        };
        let flow_hash = link.subject.as_str().to_string();
        let result: Result<ExternalSignIn<P::AccountId>, Tx<P, ExternalRejection>> =
            with_transaction(&self.inner.db, async |txn| {
                let flow = self
                    .inner
                    .flows
                    .find_pending_flow(txn, &flow_hash, &sha256(browser_secret), now, true)
                    .await?
                    .ok_or(TxError::Rollback(ExternalRejection::FlowInvalid))?;
                if flow.provider_key != provider.key || !provider.enabled {
                    return Err(TxError::Rollback(ExternalRejection::ProviderUnavailable));
                }
                if let Some(rejection) = provider.refuses_evidence(&flow) {
                    return Err(TxError::Rollback(rejection));
                }
                // Expiry is judged after the lock wait, not before it.
                let now = self.now();
                let record = self
                    .inner
                    .tokens
                    .consume_link(txn, EXTERNAL_EMAIL_VERIFICATION, secret, now)
                    .await?
                    .ok_or(TxError::Rollback(ExternalRejection::FlowInvalid))?;
                let email = record
                    .target
                    .map(VerificationTarget::into_inner)
                    .ok_or(TxError::Rollback(ExternalRejection::FlowInvalid))?;
                if !provider.domain_allowed(&email) {
                    return Err(TxError::Rollback(ExternalRejection::DomainNotAllowed));
                }
                let owner = self
                    .inner
                    .ports
                    .confirmed_owner(txn, &email)
                    .await
                    .map_err(ports_error)?;
                if let Some(owner) = owner {
                    let offered = self
                        .inner
                        .flows
                        .set_pending_link(
                            txn,
                            &flow.flow_hash,
                            &account_key::<P>(&owner).map_err(TxError::Flow)?,
                            Some(&email),
                            now,
                        )
                        .await?;
                    if !offered {
                        return Err(TxError::Rollback(ExternalRejection::FlowInvalid));
                    }
                    return Ok(ExternalSignIn::LinkPending {
                        account: owner,
                        pending: PendingLink {
                            flow_hash: flow.flow_hash.clone(),
                        },
                        return_path: flow.return_path.clone(),
                    });
                }
                let profile = ExternalAuthProfile {
                    identity_namespace: flow.identity_namespace.clone(),
                    subject: flow.subject.clone(),
                    email: Some(email.clone()),
                    email_verified: true,
                    display_name: flow.display_name.clone(),
                    preferred_username: flow.preferred_username.clone(),
                };
                let account = self
                    .provision_and_link(txn, provider, &profile, &email, now)
                    .await?
                    .ok_or(TxError::Rollback(ExternalRejection::RegistrationClosed))?;
                if !self
                    .inner
                    .flows
                    .consume_pending_flow(txn, &flow.flow_hash, now)
                    .await?
                {
                    return Err(TxError::Rollback(ExternalRejection::FlowInvalid));
                }
                Ok(ExternalSignIn::SignedIn {
                    account,
                    provisioned: true,
                    return_path: flow.return_path.clone(),
                })
            })
            .await;
        finish(result, ExternalSignIn::Rejected)
    }

    /// Links by local password from the browser that started the flow,
    /// through the same [`CredentialVerifier`] as local sign-in (backoff
    /// first, one hash, dummy for unknown accounts). An accepted password is
    /// only the first factor: the result is a pending link to that account.
    ///
    /// # Errors
    ///
    /// Returns a [`FlowError`].
    pub async fn link_with_password(
        &self,
        provider: &ExternalProviderPolicy,
        flow_token: &str,
        browser_secret: &str,
        attempt: CredentialAttempt<'_>,
    ) -> Result<PasswordLink<P::AccountId>, FlowError<P::Error>> {
        let now = self.now();
        let Some(flow) = self
            .inner
            .flows
            .find_pending_flow(
                &self.inner.db,
                &sha256(flow_token),
                &sha256(browser_secret),
                now,
                false,
            )
            .await?
        else {
            return Ok(PasswordLink::Rejected(ExternalRejection::FlowInvalid));
        };
        if flow.provider_key != provider.key || !provider.enabled {
            return Ok(PasswordLink::Rejected(
                ExternalRejection::ProviderUnavailable,
            ));
        }
        if let Some(rejection) = provider.refuses_evidence(&flow) {
            return Ok(PasswordLink::Rejected(rejection));
        }
        let ports = &self.inner.ports;
        let db = &self.inner.db;
        let outcome = self
            .inner
            .credentials
            .verify(
                attempt,
                |identifier| ports.normalize_login_identifier(identifier),
                |canonical| {
                    let canonical = canonical.to_string();
                    async move { ports.find_credentials(db, &canonical).await }
                },
            )
            .await
            .map_err(|error| match error {
                aster_forge_auth::CredentialError::Lookup(error) => FlowError::Ports(error),
                aster_forge_auth::CredentialError::PasswordWork(error) => {
                    FlowError::Password(error)
                }
            })?;
        Ok(match outcome {
            CredentialOutcome::Accepted(verified) => {
                let account = verified.into_account().id;
                // The link is offered to this account only, without a tied
                // address: the password proved the account, not an address.
                let offered = self
                    .inner
                    .flows
                    .set_pending_link(
                        &self.inner.db,
                        &flow.flow_hash,
                        &account_key::<P>(&account)?,
                        None,
                        self.now(),
                    )
                    .await?;
                if !offered {
                    return Ok(PasswordLink::Rejected(ExternalRejection::FlowInvalid));
                }
                PasswordLink::LinkPending {
                    account,
                    pending: PendingLink {
                        flow_hash: flow.flow_hash,
                    },
                    return_path: flow.return_path,
                }
            }
            CredentialOutcome::Rejected(rejection) => PasswordLink::InvalidCredentials(rejection),
            CredentialOutcome::Backoff {
                retry_after_seconds,
            } => PasswordLink::Backoff {
                retry_after_seconds,
            },
        })
    }

    /// Completes a pending link inside the product's transaction that also
    /// finishes the account's full authentication (after MFA, with the
    /// session). Re-checks, on the locked flow and account rows: the browser,
    /// the provider, that `account` is active, still has the confirmed
    /// address the link was tied to (if any) in an allowed domain, and that
    /// the identity is not linked elsewhere; then consumes the flow and links.
    ///
    /// On `Ok(Err(_))` roll the transaction back: a refusal after the flow
    /// was consumed (a concurrent link of the same identity) leaves the
    /// consumption in the transaction.
    ///
    /// # Errors
    ///
    /// Returns a [`FlowError`].
    pub async fn complete_pending_link(
        &self,
        txn: &DatabaseTransaction,
        provider: &ExternalProviderPolicy,
        pending: &PendingLink,
        browser_secret: &str,
        account: &P::AccountId,
    ) -> Result<Result<LinkedIdentity, ExternalRejection>, FlowError<P::Error>> {
        let now = self.now();
        let store = &self.inner.flows;
        let Some(flow) = store
            .find_pending_flow(txn, &pending.flow_hash, &sha256(browser_secret), now, true)
            .await?
        else {
            return Ok(Err(ExternalRejection::FlowInvalid));
        };
        if flow.provider_key != provider.key || !provider.enabled {
            return Ok(Err(ExternalRejection::ProviderUnavailable));
        }
        if let Some(rejection) = provider.refuses_evidence(&flow) {
            return Ok(Err(rejection));
        }
        let account_key = account_key::<P>(account)?;
        if flow.link_account.as_deref() != Some(account_key.as_str()) {
            return Ok(Err(ExternalRejection::LinkAccountMismatch));
        }
        let Some(snapshot) = self
            .inner
            .ports
            .lock_account(txn, account)
            .await
            .map_err(FlowError::Ports)?
            .filter(|snapshot| snapshot.active)
        else {
            return Ok(Err(ExternalRejection::AccountUnavailable));
        };
        if flow
            .email
            .as_deref()
            .is_some_and(|email| snapshot.email != email || !snapshot.email_verified)
        {
            return Ok(Err(ExternalRejection::EmailNoLongerOwned));
        }
        if !provider.domain_allowed(&snapshot.email) {
            return Ok(Err(ExternalRejection::DomainNotAllowed));
        }
        let hash = identity_hash(&flow.identity_namespace, &flow.subject);
        // Expiry is judged after the lock waits, not before them.
        let now = self.now();
        let existing = store
            .find_identity(txn, &flow.identity_namespace, &flow.subject)
            .await?;
        if existing
            .as_ref()
            .is_some_and(|existing| existing.account != account_key)
        {
            return Ok(Err(ExternalRejection::IdentityLinkedElsewhere));
        }
        if !store
            .consume_pending_flow(txn, &flow.flow_hash, now)
            .await?
        {
            return Ok(Err(ExternalRejection::FlowInvalid));
        }
        let owner = store
            .insert_identity(
                txn,
                &IdentityRecord {
                    identity_hash: hash.clone(),
                    account: account_key.clone(),
                    provider_key: provider.key.clone(),
                    identity_namespace: flow.identity_namespace.clone(),
                    subject: flow.subject.clone(),
                    email_snapshot: flow.email.clone(),
                    display_name_snapshot: flow.display_name.clone(),
                    created_at: now,
                    last_login_at: Some(now),
                },
            )
            .await?;
        if owner != account_key {
            return Ok(Err(ExternalRejection::IdentityLinkedElsewhere));
        }
        let created = existing.is_none();
        Ok(Ok(LinkedIdentity {
            identity_hash: hash,
            created,
        }))
    }

    /// The identities linked to `account`.
    ///
    /// # Errors
    ///
    /// Returns a [`FlowError`].
    pub async fn linked_identities(
        &self,
        account: &P::AccountId,
    ) -> Result<Vec<IdentityRecord>, FlowError<P::Error>> {
        Ok(self
            .inner
            .flows
            .list_identities(&self.inner.db, &account_key::<P>(account)?)
            .await?)
    }

    /// Unlinks one identity of `account`; `false` when it is not linked to
    /// this account.
    ///
    /// # Errors
    ///
    /// Returns a [`FlowError`].
    pub async fn unlink_identity(
        &self,
        account: &P::AccountId,
        identity_hash: &str,
    ) -> Result<bool, FlowError<P::Error>> {
        Ok(self
            .inner
            .flows
            .delete_identity(&self.inner.db, &account_key::<P>(account)?, identity_hash)
            .await?)
    }

    /// Unlinks every identity of `account`, in the product's account-deletion
    /// transaction.
    ///
    /// # Errors
    ///
    /// Returns a [`FlowError`].
    pub async fn unlink_all(
        &self,
        txn: &DatabaseTransaction,
        account: &P::AccountId,
    ) -> Result<u64, FlowError<P::Error>> {
        Ok(self
            .inner
            .flows
            .delete_account_identities(txn, &account_key::<P>(account)?)
            .await?)
    }

    /// Deletes expired sign-in and pending flows, for a periodic cleanup
    /// task (verification links and cooldowns are cleaned by
    /// [`VerificationStore::delete_expired`]).
    ///
    /// # Errors
    ///
    /// Returns a [`FlowError`].
    pub async fn delete_expired(&self) -> Result<u64, FlowError<P::Error>> {
        Ok(self
            .inner
            .flows
            .delete_expired(&self.inner.db, self.now())
            .await?)
    }
}

fn finish<T, E>(
    result: Result<T, TxError<E, ExternalRejection>>,
    rejected: impl FnOnce(ExternalRejection) -> T,
) -> Result<T, FlowError<E>> {
    match result {
        Ok(value) => Ok(value),
        Err(TxError::Rollback(rejection)) => Ok(rejected(rejection)),
        Err(TxError::Flow(error)) => Err(error),
    }
}

fn parse_account<P: ExternalAccountPorts>(
    account: &str,
) -> Result<P::AccountId, Tx<P, ExternalRejection>> {
    account
        .parse()
        .map_err(|_| TxError::Flow(FlowError::InvalidAccountId))
}

/// The stored form of an account id: its `Display`, 1 to 191 bytes, without
/// surrounding whitespace or control characters (`MySQL`'s binary collation
/// ignores trailing spaces, so they could merge two accounts).
fn account_key<P: ExternalAccountPorts>(
    account: &P::AccountId,
) -> Result<String, FlowError<P::Error>> {
    VerificationSubject::new(account.to_string())
        .map(|subject| subject.as_str().to_string())
        .map_err(|_| FlowError::InvalidAccountId)
}

fn ports_error<E, R>(error: E) -> TxError<E, R> {
    TxError::Flow(FlowError::Ports(error))
}

fn identity_fits(profile: &ExternalAuthProfile) -> bool {
    let fits =
        |value: &str| !value.is_empty() && value.len() <= MAX_EXTERNAL_AUTH_IDENTITY_PART_LEN;
    fits(&profile.identity_namespace) && fits(&profile.subject)
}

/// Provider display names and usernames are snapshots; long ones are cut at a
/// character boundary rather than refused.
fn truncated(value: Option<&str>) -> Option<String> {
    truncated_to(value, 255)
}

fn truncated_to(value: Option<&str>, max: usize) -> Option<String> {
    value.map(|value| {
        let mut end = value.len().min(max);
        while !value.is_char_boundary(end) {
            end -= 1;
        }
        value[..end].to_string()
    })
}

fn deadline(now: DateTime<Utc>, ttl: Duration) -> DateTime<Utc> {
    chrono::Duration::from_std(ttl)
        .ok()
        .and_then(|ttl| now.checked_add_signed(ttl))
        .unwrap_or(now)
}

fn random_secret() -> String {
    use base64::Engine as _;
    use rand::RngExt as _;
    let bytes: [u8; SECRET_BYTES] = rand::rng().random();
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn sha256(value: &str) -> String {
    aster_forge_crypto::sha256_hex(value.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::truncated_to;

    #[test]
    fn snapshots_are_cut_at_character_boundaries_and_short_ones_kept() {
        assert_eq!(truncated_to(None, 3), None);
        assert_eq!(truncated_to(Some("abc"), 3).as_deref(), Some("abc"));
        assert_eq!(truncated_to(Some("abcd"), 3).as_deref(), Some("abc"));
        assert_eq!(truncated_to(Some("aé"), 2).as_deref(), Some("a"));
        let long = "x".repeat(256);
        assert_eq!(
            super::truncated(Some(&long)).map(|value| value.len()),
            Some(255)
        );
    }
}
