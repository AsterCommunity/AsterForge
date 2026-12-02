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
//! 2. A provider-verified email that a local account has confirmed: with
//!    [`VerifiedEmailLinking::OfferLink`], a **pending link** to that
//!    account, which completes only inside the account's full authentication
//!    (including its MFA) through
//!    [`ExternalAccountFlows::complete_pending_link`]; otherwise email
//!    verification or a password link.
//! 3. A provider-verified email nobody owns: with
//!    [`AccountProvisioning::Automatic`], a new account (the product creates
//!    it) linked to the identity.
//! 4. Anything else (no email, an unverified email, provisioning refused):
//!    a pending flow for email verification or a password link.
//!
//! The kernel never links an existing account on the strength of a mailed
//! code alone: verifying an address another account owns yields a pending
//! link, never a session or a link by itself.
//!
//! # Evidence
//!
//! One rule decides, at the callback and at every later step of a pending
//! flow, whether the provider's evidence satisfies the provider's current
//! policy ([`ExternalProviderPolicy`]): with
//! [`EmailRequirement::ProviderVerified`] the provider must have asserted a
//! verified address, and with an [`AllowedDomains`] list that address must be
//! in an allowed domain. A mailed link or a password is never provider
//! evidence.

use std::sync::Arc;
use std::time::Duration;

use aster_forge_auth::{
    Clock, CredentialAccount, CredentialAttempt, CredentialError, CredentialOutcome,
    CredentialRejection, CredentialVerifier, SystemClock,
};
use aster_forge_db::external_auth::{
    BrowserBinding, ExternalAuthFlowStore, FlowHash, IdentityHash, IdentityOwner, IdentityRecord,
    IdentityTouch, LinkBasis, LinkOffer, LoginFlowRecord, MAX_EXTERNAL_AUTH_IDENTITY_PART_LEN,
    MAX_EXTERNAL_AUTH_URL_LEN, NewIdentity, OfferOutcome, PendingFlow, PendingFlowRecord,
    StateHash,
};
use aster_forge_db::verification::{
    CooldownDecision, CooldownKey, Lifetime, LinkSecret, VerificationPurpose, VerificationStore,
    VerificationSubject, VerificationTarget,
};
use aster_forge_external_auth::{
    ExternalAuthAuthorizationStart, ExternalAuthCallback, ExternalAuthProfile,
};
use chrono::{DateTime, Utc};
use sea_orm::{DatabaseConnection, DatabaseTransaction};

use aster_forge_validation::email::ascii_domain;
use aster_forge_validation::{ValidationError, ValidationErrorKind};

use aster_forge_db::transaction::{begin, commit, rollback};

use crate::error::{Abort, transact};
use crate::ports::{Requirement, account_id_of, account_key_of};
use crate::{
    AccountMail, AccountPorts, AccountSnapshot, FlowError, LoginIdentifier, NormalizedEmail,
    Username, WallClock,
};

const EXTERNAL_EMAIL_VERIFICATION: VerificationPurpose =
    VerificationPurpose::new("external.email_verification");

/// Random bytes in browser binding secrets and flow tokens (256 bits).
const SECRET_BYTES: usize = 32;
/// Longest stored provider display name or username snapshot, in bytes.
const MAX_SNAPSHOT_LEN: usize = 255;
/// Longest stored provider email snapshot, in bytes.
const MAX_EMAIL_SNAPSHOT_LEN: usize = 320;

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

    /// The account and local password hash for a login identifier, looked
    /// up by its canonical key compared byte-exactly (the same lookup local
    /// sign-in uses).
    async fn find_credentials(
        &self,
        db: &DatabaseConnection,
        identifier: &LoginIdentifier,
    ) -> Result<Option<CredentialRecord<Self::AccountId>>, Self::Error>;
}

/// What [`ExternalAccountPorts::provision_account`] creates an account from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProvisionRequest<'a> {
    /// The provider the identity signed in with.
    pub provider_key: &'a str,
    /// The verified address.
    pub email: &'a NormalizedEmail,
    /// The provider's display name.
    pub display_name: Option<&'a str>,
    /// A username derived under the credential verifier's
    /// [`UsernamePolicy`](aster_forge_validation::username::UsernamePolicy)
    /// from the provider's preferred username or, failing that, the address's
    /// local part; `None` when neither fits. When it is taken, try
    /// `UsernamePolicy::with_suffix` candidates.
    pub username: Option<&'a Username>,
}

/// An account's local credentials, for the password link.
#[derive(Clone)]
pub struct CredentialRecord<Id> {
    /// The account.
    pub id: Id,
    /// The stored login value the lookup matched (the username or email
    /// column, as stored); the verifier compares it byte for byte with the
    /// identifier's canonical key.
    pub login: String,
    /// Its local password hash; `None` for accounts without one.
    pub password_hash: Option<String>,
}

impl<Id: Send> CredentialAccount for CredentialRecord<Id> {
    fn login_key(&self) -> &str {
        &self.login
    }

    fn password_hash(&self) -> Option<&str> {
        self.password_hash.as_deref()
    }
}

/// Whether a provider accepts sign-ins.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderStatus {
    /// Sign-ins and pending flows proceed.
    Enabled,
    /// Every step is refused with [`ExternalRejection::ProviderUnavailable`].
    Disabled,
}

/// Whether a verified address nobody owns gets a new account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountProvisioning {
    /// Never: an identity whose address nobody owns can only link to an
    /// existing account (password link); confirming its mailed address is
    /// refused with [`ExternalRejection::ProvisioningDisabled`].
    Never,
    /// Only after the kernel verified the address by mail
    /// ([`ExternalAccountFlows::confirm_email_verification`]); a
    /// provider-verified address alone continues with email verification.
    AfterMailVerification,
    /// For a provider-verified address at the callback, and after mail
    /// verification.
    Automatic,
}

impl AccountProvisioning {
    /// Whether a provider-verified address nobody owns gets an account at
    /// the callback.
    const fn at_callback(self) -> bool {
        match self {
            Self::Automatic => true,
            Self::AfterMailVerification | Self::Never => false,
        }
    }

    /// Whether an address the kernel verified by mail gets an account.
    const fn after_mail_verification(self) -> bool {
        match self {
            Self::Automatic | Self::AfterMailVerification => true,
            Self::Never => false,
        }
    }
}

/// What provisioning an account for an address came to.
enum Provisioning<Id> {
    Provisioned(Id),
    /// The product refused (registration closed, its own policy).
    Refused,
    /// An account already holds the address without having confirmed it.
    AddressOccupied,
}

/// What a provider-verified address that a local account has confirmed
/// leads to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerifiedEmailLinking {
    /// A pending link to that account, completed inside its full
    /// authentication.
    OfferLink,
    /// Email verification or a password link, like any other identity.
    Off,
}

/// Whether the provider must assert a verified address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmailRequirement {
    /// Identities without a provider-verified address are refused.
    ProviderVerified,
    /// Identities without one continue with email verification or a password
    /// link.
    Optional,
}

/// The domains allowed to sign in or link with a provider.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AllowedDomains(Vec<String>);

impl AllowedDomains {
    /// Every domain.
    #[must_use]
    pub const fn any() -> Self {
        Self(Vec::new())
    }

    /// Only `domains`, compared in their ASCII (IDNA) form whatever form
    /// either side is written in (`bücher.example` and
    /// `xn--bcher-kva.example` are one domain); an empty list allows every
    /// domain.
    ///
    /// # Errors
    ///
    /// Returns a `ValidationError` for an entry with a leading `@` (a domain
    /// list holds domains, not addresses) or one IDNA rejects.
    pub fn only<I, D>(domains: I) -> Result<Self, ValidationError>
    where
        I: IntoIterator<Item = D>,
        D: AsRef<str>,
    {
        domains
            .into_iter()
            .map(|domain| {
                let domain = domain.as_ref().trim();
                if domain.starts_with('@') {
                    return Err(ValidationError::new(
                        ValidationErrorKind::Malformed,
                        "allowed_domains",
                        "allowed domains are written without a leading '@'",
                    ));
                }
                ascii_domain(domain)
            })
            .collect::<Result<_, _>>()
            .map(Self)
    }

    /// Whether only listed domains are allowed.
    #[must_use]
    pub const fn is_restricted(&self) -> bool {
        !self.0.is_empty()
    }

    /// Whether `email` is in an allowed domain.
    #[must_use]
    pub fn allows(&self, email: &NormalizedEmail) -> bool {
        !self.is_restricted()
            || email
                .ascii_domain()
                .is_ok_and(|domain| self.0.contains(&domain))
    }
}

/// The provider's current policy, read by the product from its provider
/// configuration at every step (a change mid-flow applies immediately).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalProviderPolicy {
    /// The provider's stable key.
    pub key: String,
    /// Whether it accepts sign-ins.
    pub status: ProviderStatus,
    /// Whether verified addresses nobody owns get accounts.
    pub provisioning: AccountProvisioning,
    /// What a verified address an account has confirmed leads to.
    pub verified_email_linking: VerifiedEmailLinking,
    /// Whether the provider must assert a verified address.
    pub email_requirement: EmailRequirement,
    /// Domains allowed to sign in or link.
    pub allowed_domains: AllowedDomains,
}

impl ExternalProviderPolicy {
    /// Whether this policy lets a flow started with `provider_key` proceed.
    fn admits(&self, provider_key: &str) -> Result<(), ExternalRejection> {
        match self.status {
            ProviderStatus::Enabled if self.key == provider_key => Ok(()),
            ProviderStatus::Enabled | ProviderStatus::Disabled => {
                Err(ExternalRejection::ProviderUnavailable)
            }
        }
    }

    /// The evidence rule (see the module docs), for the provider-verified
    /// address a flow carries.
    fn check_evidence(
        &self,
        provider_email: Option<&NormalizedEmail>,
    ) -> Result<(), ExternalRejection> {
        match (provider_email, self.email_requirement) {
            (None, EmailRequirement::ProviderVerified) => Err(ExternalRejection::EmailRequired),
            (None, EmailRequirement::Optional) if self.allowed_domains.is_restricted() => {
                Err(ExternalRejection::DomainNotAllowed)
            }
            (None, EmailRequirement::Optional) => Ok(()),
            (Some(email), EmailRequirement::ProviderVerified | EmailRequirement::Optional) => {
                self.check_domain(email)
            }
        }
    }

    fn check_domain(&self, email: &NormalizedEmail) -> Result<(), ExternalRejection> {
        if self.allowed_domains.allows(email) {
            Ok(())
        } else {
            Err(ExternalRejection::DomainNotAllowed)
        }
    }
}

/// Lifetimes and cooldown of the external flows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExternalFlowPolicy {
    /// How long a started sign-in waits for its callback.
    pub login_flow_ttl: Lifetime,
    /// How long a pending flow (verification, password link, pending link)
    /// lives.
    pub pending_flow_ttl: Lifetime,
    /// How long an email-verification link stays valid.
    pub email_verification_ttl: Lifetime,
    /// Cooldown between verification mails to one address.
    pub email_verification_cooldown: Lifetime,
}

impl Default for ExternalFlowPolicy {
    /// 5-minute sign-in, 30-minute pending flow and link, 60-second cooldown.
    fn default() -> Self {
        Self {
            login_flow_ttl: Lifetime::from_secs(5 * 60),
            pending_flow_ttl: Lifetime::from_secs(30 * 60),
            email_verification_ttl: Lifetime::from_secs(30 * 60),
            email_verification_cooldown: Lifetime::from_secs(60),
        }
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
    /// The product refused to create an account for the verified address.
    RegistrationClosed,
    /// The provider's policy does not create accounts at this step
    /// ([`AccountProvisioning`]).
    ProvisioningDisabled,
    /// An account holds the address but has not confirmed it, so none is
    /// created for it; that account confirms its address, or the identity
    /// links to it by password.
    AddressPendingConfirmation,
    /// The identity is linked through another provider than the one signing
    /// in.
    IdentityProviderMismatch,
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

    fn random() -> Self {
        use base64::Engine as _;
        use rand::RngExt as _;
        let bytes: [u8; SECRET_BYTES] = rand::rng().random();
        Self(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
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

/// A link waiting for the account's full authentication. Carries no secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingLink(FlowHash);

impl PendingLink {
    /// An opaque id to keep across requests (for example while the account
    /// completes MFA). It is not a secret: completing also requires the
    /// browser binding, and only the account the link was offered to.
    #[must_use]
    pub fn id(&self) -> &str {
        self.0.as_str()
    }

    /// Restores a pending link from [`id`](Self::id); `None` for anything
    /// that cannot be one.
    #[must_use]
    pub fn parse(id: &str) -> Option<Self> {
        FlowHash::parse(id).map(Self)
    }
}

/// Result of a sign-in step.
#[derive(Debug)]
#[must_use]
pub enum ExternalSignIn<Id> {
    /// The identity's linked account signs in (after the product's state
    /// checks and MFA).
    SignedIn {
        /// The account.
        account: Id,
        /// Where to go next.
        return_path: String,
    },
    /// This step created the account, linked to the identity; it signs in.
    Provisioned {
        /// The new account.
        account: Id,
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
#[must_use]
pub enum LinkedIdentity {
    /// This call linked the identity.
    Created(IdentityHash),
    /// The identity was already linked to the account.
    AlreadyLinked(IdentityHash),
}

impl LinkedIdentity {
    /// The identity's stable id.
    #[must_use]
    pub const fn identity(&self) -> &IdentityHash {
        match self {
            Self::Created(identity) | Self::AlreadyLinked(identity) => identity,
        }
    }
}

/// A live pending flow that passed the provider's current policy: the only
/// form the steps act on.
struct OpenFlow {
    flow: PendingFlow,
    offer: Option<LinkOffer>,
}

impl OpenFlow {
    fn checked(
        record: PendingFlowRecord,
        provider: &ExternalProviderPolicy,
    ) -> Result<Self, ExternalRejection> {
        let PendingFlowRecord { flow, offer } = record;
        provider.admits(&flow.provider_key)?;
        let provider_email = flow
            .provider_email
            .as_deref()
            .map(NormalizedEmail::parse)
            .transpose()
            .map_err(|_| ExternalRejection::FlowInvalid)?;
        provider.check_evidence(provider_email.as_ref())?;
        Ok(Self { flow, offer })
    }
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
    clock: WallClock,
}

type Tx<P, R> = Abort<<P as AccountPorts>::Error, R>;

impl<P: ExternalAccountPorts, C: Clock> ExternalAccountFlows<P, C> {
    /// A kernel over the product's writer connection, ports, the shared
    /// credential verifier (the same one local sign-in uses) and the stores
    /// connected at startup, with the system clock.
    #[must_use]
    pub fn new(
        db: DatabaseConnection,
        ports: P,
        credentials: CredentialVerifier<C>,
        tokens: VerificationStore,
        flows: ExternalAuthFlowStore,
        policy: ExternalFlowPolicy,
    ) -> Self {
        Self::with_clock(db, ports, credentials, tokens, flows, policy, Utc::now)
    }

    /// As [`new`](Self::new) with an injected clock, for tests.
    #[must_use]
    pub fn with_clock(
        db: DatabaseConnection,
        ports: P,
        credentials: CredentialVerifier<C>,
        tokens: VerificationStore,
        flows: ExternalAuthFlowStore,
        policy: ExternalFlowPolicy,
        clock: impl Fn() -> DateTime<Utc> + Send + Sync + 'static,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                db,
                ports,
                flows,
                tokens,
                credentials,
                policy,
                clock: Arc::new(clock),
            }),
        }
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
        match provider.status {
            ProviderStatus::Enabled => {}
            ProviderStatus::Disabled => return Ok(Err(ExternalRejection::ProviderUnavailable)),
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
        let browser_secret = BrowserSecret::random();
        let policy = self.inner.policy;
        self.inner
            .flows
            .insert_login_flow(
                &self.inner.db,
                LoginFlowRecord {
                    state: StateHash::of(&start.state),
                    browser: BrowserBinding::of(browser_secret.expose()),
                    provider_key: provider.key.clone(),
                    nonce: start.nonce,
                    pkce_verifier: start.pkce_verifier,
                    redirect_uri: redirect_uri.to_string(),
                    return_path,
                    expires_at: policy.login_flow_ttl.after(now)?,
                },
                now,
            )
            .await?;
        Ok(Ok(LoginStarted {
            authorization_url: start.authorization_url,
            state: start.state,
            browser_secret,
            // A pending flow can start as late as the end of the sign-in
            // flow and then lives its own TTL.
            max_age: policy
                .login_flow_ttl
                .get()
                .saturating_add(policy.pending_flow_ttl.get()),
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
        transact(
            &self.inner.db,
            async |txn| -> Result<_, Abort<P::Error, std::convert::Infallible>> {
                Ok(self
                    .inner
                    .flows
                    .consume_login_flow(
                        txn,
                        &StateHash::of(state),
                        &BrowserBinding::of(browser_secret),
                        self.now(),
                    )
                    .await?
                    .map(|flow| LoginCallback { flow }))
            },
            |never| match never {},
        )
        .await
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
        if let Err(rejection) = provider.admits(&flow.provider_key) {
            return Ok(ExternalSignIn::Rejected(rejection));
        }
        if !identity_fits(profile) {
            return Ok(ExternalSignIn::Rejected(ExternalRejection::FlowInvalid));
        }
        let verified_email = profile
            .email
            .as_deref()
            .filter(|_| profile.email_verified)
            .and_then(|email| NormalizedEmail::parse(email).ok());
        // Refused here rather than at a later step, which the same rule
        // would refuse.
        if let Err(rejection) = provider.check_evidence(verified_email.as_ref()) {
            return Ok(ExternalSignIn::Rejected(rejection));
        }
        let now = self.now();
        let return_path = flow.return_path.clone();
        transact(
            &self.inner.db,
            async |txn| {
                let store = &self.inner.flows;
                if let Some(identity) = store
                    .find_identity(txn, &profile.identity_namespace, &profile.subject)
                    .await?
                {
                    let account = self
                        .sign_in_linked(txn, provider, &identity, profile, now)
                        .await?;
                    return Ok(ExternalSignIn::SignedIn {
                        account,
                        return_path: return_path.clone(),
                    });
                }
                if let Some(email) = &verified_email {
                    let owner = self
                        .inner
                        .ports
                        .confirmed_owner(txn, email)
                        .await
                        .map_err(Abort::ports)?;
                    match (owner, provider.verified_email_linking) {
                        (Some(owner), VerifiedEmailLinking::OfferLink) => {
                            let (_, pending) = self
                                .new_pending_flow(txn, &flow, provider, profile, Some(email), now)
                                .await?;
                            self.offer(
                                txn,
                                &pending,
                                &owner,
                                LinkBasis::ConfirmedEmail(email.as_str().to_string()),
                                now,
                            )
                            .await?;
                            return Ok(ExternalSignIn::LinkPending {
                                account: owner,
                                pending,
                                return_path: return_path.clone(),
                            });
                        }
                        (None, _) if provider.provisioning.at_callback() => {
                            match self
                                .provision_and_link(txn, provider, profile, email, now)
                                .await?
                            {
                                Provisioning::Provisioned(account) => {
                                    return Ok(ExternalSignIn::Provisioned {
                                        account,
                                        return_path: return_path.clone(),
                                    });
                                }
                                // Continue with verification or a password
                                // link, as for any other identity.
                                Provisioning::Refused | Provisioning::AddressOccupied => {}
                            }
                        }
                        (Some(_), VerifiedEmailLinking::Off) | (None, _) => {}
                    }
                }
                let (flow_token, _) = self
                    .new_pending_flow(txn, &flow, provider, profile, verified_email.as_ref(), now)
                    .await?;
                Ok(ExternalSignIn::VerificationRequired {
                    flow_token,
                    return_path: return_path.clone(),
                })
            },
            ExternalSignIn::Rejected,
        )
        .await
    }

    /// Signs the linked identity's account in, recording the sign-in only
    /// while the identity is still linked to the account just read: an unlink
    /// or relink committed in between must not sign the old account in.
    async fn sign_in_linked(
        &self,
        txn: &DatabaseTransaction,
        provider: &ExternalProviderPolicy,
        identity: &IdentityRecord,
        profile: &ExternalAuthProfile,
        now: DateTime<Utc>,
    ) -> Result<P::AccountId, Tx<P, ExternalRejection>> {
        // An identity signs in only through the provider it was linked
        // with: two providers sharing an issuer cannot sign each other's
        // identities in, and disabling one blocks its identities.
        if identity.provider_key != provider.key {
            return Err(Abort::Rollback(ExternalRejection::IdentityProviderMismatch));
        }
        let account = account_id_of(identity.account.as_str())?;
        match self
            .inner
            .flows
            .touch_identity(
                txn,
                identity,
                truncated(profile.email.as_deref(), MAX_EMAIL_SNAPSHOT_LEN).as_deref(),
                truncated(profile.display_name.as_deref(), MAX_SNAPSHOT_LEN).as_deref(),
                now,
            )
            .await?
        {
            IdentityTouch::Recorded => Ok(account),
            IdentityTouch::NoLongerLinked => Err(Abort::Rollback(ExternalRejection::FlowInvalid)),
        }
    }

    /// Offers the pending flow's link to `account` only.
    async fn offer(
        &self,
        conn: &DatabaseTransaction,
        pending: &PendingLink,
        account: &P::AccountId,
        basis: LinkBasis,
        now: DateTime<Utc>,
    ) -> Result<(), Tx<P, ExternalRejection>> {
        let offer = LinkOffer {
            account: account_key_of(account)?,
            basis,
        };
        match self
            .inner
            .flows
            .offer_link(conn, &pending.0, &offer, now)
            .await?
        {
            OfferOutcome::Offered => Ok(()),
            OfferOutcome::FlowClosed => Err(Abort::Rollback(ExternalRejection::FlowInvalid)),
        }
    }

    async fn new_pending_flow(
        &self,
        txn: &DatabaseTransaction,
        flow: &LoginFlowRecord,
        provider: &ExternalProviderPolicy,
        profile: &ExternalAuthProfile,
        provider_email: Option<&NormalizedEmail>,
        now: DateTime<Utc>,
    ) -> Result<(BrowserSecret, PendingLink), Tx<P, ExternalRejection>> {
        let token = BrowserSecret::random();
        let hash = FlowHash::of(token.expose());
        self.inner
            .flows
            .insert_pending_flow(
                txn,
                PendingFlow {
                    flow: hash.clone(),
                    browser: flow.browser.clone(),
                    provider_key: provider.key.clone(),
                    identity_namespace: profile.identity_namespace.clone(),
                    subject: profile.subject.clone(),
                    provider_email: provider_email.map(|email| email.as_str().to_string()),
                    display_name: truncated(profile.display_name.as_deref(), MAX_SNAPSHOT_LEN),
                    preferred_username: truncated(
                        profile.preferred_username.as_deref(),
                        MAX_SNAPSHOT_LEN,
                    ),
                    return_path: flow.return_path.clone(),
                    expires_at: self.inner.policy.pending_flow_ttl.after(now)?,
                },
                now,
            )
            .await?;
        Ok((token, PendingLink(hash)))
    }

    /// Provisions an account through the product and links the identity to
    /// it, unless an account already holds the address (confirmed or not)
    /// or the product refuses.
    async fn provision_and_link(
        &self,
        txn: &DatabaseTransaction,
        provider: &ExternalProviderPolicy,
        identity: &ExternalAuthProfile,
        email: &NormalizedEmail,
        now: DateTime<Utc>,
    ) -> Result<Provisioning<P::AccountId>, Tx<P, ExternalRejection>> {
        // The occupant is found on its locked row, not through the
        // product's unique constraint failing inside `provision_account`.
        if self
            .inner
            .ports
            .lock_account_by_email(txn, email)
            .await
            .map_err(Abort::ports)?
            .is_some()
        {
            return Ok(Provisioning::AddressOccupied);
        }
        // The product's one username policy, the one its login parses with.
        let usernames = self.inner.credentials.username_policy();
        let username = identity
            .preferred_username
            .as_deref()
            .and_then(|hint| usernames.derive(hint))
            .or_else(|| {
                email
                    .as_str()
                    .split('@')
                    .next()
                    .and_then(|local| usernames.derive(local))
            });
        let Some(account) = self
            .inner
            .ports
            .provision_account(
                txn,
                &ProvisionRequest {
                    provider_key: &provider.key,
                    email,
                    display_name: identity.display_name.as_deref(),
                    username: username.as_ref(),
                },
            )
            .await
            .map_err(Abort::ports)?
        else {
            return Ok(Provisioning::Refused);
        };
        let link = NewIdentity {
            account: account_key_of(&account)?,
            provider_key: provider.key.clone(),
            identity_namespace: identity.identity_namespace.clone(),
            subject: identity.subject.clone(),
            email_snapshot: Some(email.as_str().to_string()),
            display_name_snapshot: truncated(identity.display_name.as_deref(), MAX_SNAPSHOT_LEN),
            linked_at: now,
        };
        match self.inner.flows.insert_identity(txn, &link).await? {
            IdentityOwner::ThisAccount => Ok(Provisioning::Provisioned(account)),
            IdentityOwner::OtherAccount => {
                Err(Abort::Rollback(ExternalRejection::IdentityLinkedElsewhere))
            }
        }
    }

    /// The live pending flow `flow` of this browser, checked against the
    /// provider's current policy.
    async fn find_open(
        &self,
        flow: &FlowHash,
        browser_secret: &str,
        provider: &ExternalProviderPolicy,
    ) -> Result<Result<OpenFlow, ExternalRejection>, FlowError<P::Error>> {
        let record = self
            .inner
            .flows
            .find_pending_flow(
                &self.inner.db,
                flow,
                &BrowserBinding::of(browser_secret),
                self.now(),
            )
            .await?;
        Ok(record
            .ok_or(ExternalRejection::FlowInvalid)
            .and_then(|record| OpenFlow::checked(record, provider)))
    }

    /// As [`find_open`](Self::find_open), locking the flow in `txn`.
    async fn lock_open(
        &self,
        txn: &DatabaseTransaction,
        flow: &FlowHash,
        browser_secret: &str,
        provider: &ExternalProviderPolicy,
    ) -> Result<Result<OpenFlow, ExternalRejection>, FlowError<P::Error>> {
        let record = self
            .inner
            .flows
            .lock_pending_flow(txn, flow, &BrowserBinding::of(browser_secret), self.now())
            .await?;
        Ok(record
            .ok_or(ExternalRejection::FlowInvalid)
            .and_then(|record| OpenFlow::checked(record, provider)))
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
        email: &NormalizedEmail,
    ) -> Result<Result<(), ExternalRejection>, FlowError<P::Error>> {
        let flow = FlowHash::of(flow_token);
        aster_forge_db::pause_point!("external_auth.email_verification.before_send");
        transact(
            &self.inner.db,
            async |txn| {
                // The flow is locked and re-checked in the transaction that
                // sends: one completed or expired meanwhile sends nothing and
                // starts no cooldown.
                let open = self
                    .lock_open(txn, &flow, browser_secret, provider)
                    .await?
                    .map_err(Abort::Rollback)?;
                provider.check_domain(email).map_err(Abort::Rollback)?;
                let now = self.now();
                match self
                    .inner
                    .tokens
                    .try_start_cooldown(
                        txn,
                        EXTERNAL_EMAIL_VERIFICATION,
                        &CooldownKey::new(email.as_str()),
                        self.inner.policy.email_verification_cooldown,
                        now,
                    )
                    .await?
                {
                    CooldownDecision::CoolingDown { .. } => return Ok(Ok(())),
                    CooldownDecision::Allowed => {}
                }
                // The link never outlives the flow it completes.
                let Some(ttl) = self
                    .inner
                    .policy
                    .email_verification_ttl
                    .capped_at(open.flow.expires_at, now)
                else {
                    return Err(Abort::Rollback(ExternalRejection::FlowInvalid));
                };
                let issued = self
                    .inner
                    .tokens
                    .issue_link(
                        txn,
                        EXTERNAL_EMAIL_VERIFICATION,
                        &VerificationSubject::new(open.flow.flow.as_str())?,
                        Some(&VerificationTarget::new(email.as_str())?),
                        ttl,
                        now,
                    )
                    .await?;
                self.inner
                    .ports
                    .enqueue_mail(
                        txn,
                        AccountMail::ExternalEmailVerification {
                            to: email,
                            secret: issued.secret(),
                            provider_key: &provider.key,
                        },
                    )
                    .await
                    .map_err(Abort::ports)?;
                Ok(Ok(()))
            },
            Err,
        )
        .await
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
        let rejected = |rejection| Ok(ExternalSignIn::Rejected(rejection));
        let Some(secret) = LinkSecret::parse(secret) else {
            return rejected(ExternalRejection::FlowInvalid);
        };
        let Some(found) = self
            .inner
            .tokens
            .find_link(
                &self.inner.db,
                EXTERNAL_EMAIL_VERIFICATION,
                &secret,
                self.now(),
            )
            .await?
        else {
            return rejected(ExternalRejection::FlowInvalid);
        };
        let Some(flow) = FlowHash::parse(found.subject().as_str()) else {
            return rejected(ExternalRejection::FlowInvalid);
        };
        transact(
            &self.inner.db,
            async |txn| {
                let open = self
                    .lock_open(txn, &flow, browser_secret, provider)
                    .await?
                    .map_err(Abort::Rollback)?;
                // Expiry is judged after the lock wait, not before it.
                let now = self.now();
                let Some(target) = self
                    .inner
                    .tokens
                    .consume_link(txn, found, now)
                    .await?
                    .and_then(|record| record.target)
                else {
                    return Err(Abort::Rollback(ExternalRejection::FlowInvalid));
                };
                let Ok(email) = NormalizedEmail::parse(target.as_str()) else {
                    return Err(Abort::Rollback(ExternalRejection::FlowInvalid));
                };
                provider.check_domain(&email).map_err(Abort::Rollback)?;
                let owner = self
                    .inner
                    .ports
                    .confirmed_owner(txn, &email)
                    .await
                    .map_err(Abort::ports)?;
                let pending = PendingLink(open.flow.flow.clone());
                if let Some(owner) = owner {
                    self.offer(
                        txn,
                        &pending,
                        &owner,
                        LinkBasis::ConfirmedEmail(email.into_string()),
                        now,
                    )
                    .await?;
                    return Ok(ExternalSignIn::LinkPending {
                        account: owner,
                        pending,
                        return_path: open.flow.return_path,
                    });
                }
                self.provision_verified(txn, provider, open.flow, &email, now)
                    .await
            },
            ExternalSignIn::Rejected,
        )
        .await
    }

    /// Provisions an account for the mail-verified `email` of `flow`, under
    /// the provider's current provisioning policy, and consumes the flow.
    async fn provision_verified(
        &self,
        txn: &DatabaseTransaction,
        provider: &ExternalProviderPolicy,
        flow: PendingFlow,
        email: &NormalizedEmail,
        now: DateTime<Utc>,
    ) -> Result<ExternalSignIn<P::AccountId>, Tx<P, ExternalRejection>> {
        if !provider.provisioning.after_mail_verification() {
            return Err(Abort::Rollback(ExternalRejection::ProvisioningDisabled));
        }
        let identity = ExternalAuthProfile {
            identity_namespace: flow.identity_namespace.clone(),
            subject: flow.subject.clone(),
            email: Some(email.as_str().to_string()),
            email_verified: true,
            display_name: flow.display_name.clone(),
            preferred_username: flow.preferred_username.clone(),
        };
        let account = match self
            .provision_and_link(txn, provider, &identity, email, now)
            .await?
        {
            Provisioning::Provisioned(account) => account,
            Provisioning::Refused => {
                return Err(Abort::Rollback(ExternalRejection::RegistrationClosed));
            }
            Provisioning::AddressOccupied => {
                return Err(Abort::Rollback(
                    ExternalRejection::AddressPendingConfirmation,
                ));
            }
        };
        // Expiry is judged after the provisioning, which may wait on the
        // product's locks: a flow that expired meanwhile rolls it all back.
        if !self
            .inner
            .flows
            .consume_pending_flow(txn, &flow.flow, self.now())
            .await?
        {
            return Err(Abort::Rollback(ExternalRejection::FlowInvalid));
        }
        Ok(ExternalSignIn::Provisioned {
            account,
            return_path: flow.return_path,
        })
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
        let open = match self
            .find_open(&FlowHash::of(flow_token), browser_secret, provider)
            .await?
        {
            Ok(open) => open,
            Err(rejection) => return Ok(PasswordLink::Rejected(rejection)),
        };
        let ports = &self.inner.ports;
        let db = &self.inner.db;
        let outcome = self
            .inner
            .credentials
            .verify(attempt, |identifier| {
                let identifier = identifier.clone();
                async move { ports.find_credentials(db, &identifier).await }
            })
            .await
            .map_err(|error| match error {
                CredentialError::Lookup(error) => FlowError::Ports(error),
                CredentialError::PasswordWork(error) => FlowError::Password(error),
            })?;
        match outcome {
            CredentialOutcome::Accepted(verified) => {
                let account = verified.into_account().id;
                let pending = PendingLink(open.flow.flow);
                // The password proved the account, not an address.
                let offered = transact(
                    db,
                    async |txn| {
                        self.offer(txn, &pending, &account, LinkBasis::Password, self.now())
                            .await
                            .map(Ok)
                    },
                    Err,
                )
                .await?;
                Ok(match offered {
                    Ok(()) => PasswordLink::LinkPending {
                        account,
                        pending,
                        return_path: open.flow.return_path,
                    },
                    Err(rejection) => PasswordLink::Rejected(rejection),
                })
            }
            CredentialOutcome::Rejected(rejection) => {
                Ok(PasswordLink::InvalidCredentials(rejection))
            }
            CredentialOutcome::Backoff {
                retry_after_seconds,
            } => Ok(PasswordLink::Backoff {
                retry_after_seconds,
            }),
        }
    }

    /// Completes a pending link inside the product's transaction that also
    /// finishes the account's full authentication (after MFA, with the
    /// session).
    ///
    /// Locks the account row first, then the flow (the order the product's
    /// sign-in transaction already holds the account in), and re-checks: the
    /// browser, the provider's policy, that the link was offered to
    /// `account`, that `account` is active and still has the confirmed
    /// address the offer rests on (if any) in an allowed domain, and that the
    /// identity is not linked elsewhere; then consumes the flow and links.
    ///
    /// Runs in a savepoint of `txn`: a refusal (`Ok(Err(_))`) leaves `txn`
    /// as it was, so the product may still commit its own work.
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
        let savepoint = begin(txn).await?;
        let outcome = self
            .complete_locked(&savepoint, provider, pending, browser_secret, account)
            .await;
        match outcome {
            Ok(Ok(linked)) => {
                commit(savepoint).await?;
                Ok(Ok(linked))
            }
            Ok(Err(rejection)) => {
                rollback(savepoint).await?;
                Ok(Err(rejection))
            }
            Err(error) => {
                let _ = rollback(savepoint).await;
                Err(error)
            }
        }
    }

    async fn complete_locked(
        &self,
        txn: &DatabaseTransaction,
        provider: &ExternalProviderPolicy,
        pending: &PendingLink,
        browser_secret: &str,
        account: &P::AccountId,
    ) -> Result<Result<LinkedIdentity, ExternalRejection>, FlowError<P::Error>> {
        let Some(snapshot) = self
            .inner
            .ports
            .lock_account(txn, account)
            .await
            .map_err(FlowError::Ports)?
            .filter(AccountSnapshot::is_active)
        else {
            return Ok(Err(ExternalRejection::AccountUnavailable));
        };
        let open = match self
            .lock_open(txn, &pending.0, browser_secret, provider)
            .await?
        {
            Ok(open) => open,
            Err(rejection) => return Ok(Err(rejection)),
        };
        let account_key = account_key_of(account)?;
        let Some(offer) = open.offer.filter(|offer| offer.account == account_key) else {
            return Ok(Err(ExternalRejection::LinkAccountMismatch));
        };
        // An offer resting on a confirmed address still needs that address:
        // still the account's confirmed one, and in an allowed domain. A
        // password-based offer rests on no address; the provider's evidence
        // was checked with the flow.
        if let LinkBasis::ConfirmedEmail(email) = &offer.basis {
            let Some(email) = NormalizedEmail::parse(email)
                .ok()
                .filter(|email| snapshot.meets(Requirement::Confirmed, email))
            else {
                return Ok(Err(ExternalRejection::EmailNoLongerOwned));
            };
            if let Err(rejection) = provider.check_domain(&email) {
                return Ok(Err(rejection));
            }
        }
        // Expiry is judged after the lock waits, not before them.
        let now = self.now();
        let flow = &open.flow;
        let store = &self.inner.flows;
        let existing = store
            .find_identity(txn, &flow.identity_namespace, &flow.subject)
            .await?;
        if existing
            .as_ref()
            .is_some_and(|existing| existing.account != account_key)
        {
            return Ok(Err(ExternalRejection::IdentityLinkedElsewhere));
        }
        if !store.consume_pending_flow(txn, &flow.flow, now).await? {
            return Ok(Err(ExternalRejection::FlowInvalid));
        }
        let link = NewIdentity {
            account: account_key,
            provider_key: provider.key.clone(),
            identity_namespace: flow.identity_namespace.clone(),
            subject: flow.subject.clone(),
            email_snapshot: match offer.basis {
                LinkBasis::ConfirmedEmail(email) => Some(email),
                LinkBasis::Password => None,
            },
            display_name_snapshot: flow.display_name.clone(),
            linked_at: now,
        };
        let identity = IdentityHash::of(&flow.identity_namespace, &flow.subject);
        Ok(match store.insert_identity(txn, &link).await? {
            IdentityOwner::OtherAccount => Err(ExternalRejection::IdentityLinkedElsewhere),
            IdentityOwner::ThisAccount if existing.is_some() => {
                Ok(LinkedIdentity::AlreadyLinked(identity))
            }
            IdentityOwner::ThisAccount => Ok(LinkedIdentity::Created(identity)),
        })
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
            .list_identities(&self.inner.db, &account_key_of(account)?)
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
        identity: &IdentityHash,
    ) -> Result<bool, FlowError<P::Error>> {
        Ok(self
            .inner
            .flows
            .delete_identity(&self.inner.db, &account_key_of(account)?, identity)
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
            .delete_account_identities(txn, &account_key_of(account)?)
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

fn identity_fits(profile: &ExternalAuthProfile) -> bool {
    let fits =
        |value: &str| !value.is_empty() && value.len() <= MAX_EXTERNAL_AUTH_IDENTITY_PART_LEN;
    fits(&profile.identity_namespace) && fits(&profile.subject)
}

/// Provider snapshots are cut at a character boundary rather than refused.
fn truncated(value: Option<&str>, max: usize) -> Option<String> {
    value.map(|value| {
        let mut end = value.len().min(max);
        while !value.is_char_boundary(end) {
            end -= 1;
        }
        value[..end].to_string()
    })
}

#[cfg(test)]
mod tests {
    use super::truncated;

    #[test]
    fn snapshots_are_cut_at_character_boundaries_and_short_ones_kept() {
        assert_eq!(truncated(None, 3), None);
        assert_eq!(truncated(Some("abc"), 3).as_deref(), Some("abc"));
        assert_eq!(truncated(Some("abcd"), 3).as_deref(), Some("abc"));
        assert_eq!(truncated(Some("aé"), 2).as_deref(), Some("a"));
    }
}
