//! Contact verification and account recovery: activation, password reset,
//! email change and email sign-in codes.

use std::convert::Infallible;
use std::sync::Arc;

use aster_forge_auth::PasswordHashRuntime;
use aster_forge_db::verification::{
    CooldownDecision, CooldownKey, Lifetime, LinkSecret, VerificationCodePolicy,
    VerificationPurpose, VerificationRecord, VerificationStore, VerificationSubject,
    VerificationTarget,
};
use chrono::{DateTime, Utc};
use sea_orm::{DatabaseConnection, DatabaseTransaction};

use crate::error::{Abort, transact};
use crate::ports::{Requirement, subject_of};
use crate::{
    AccountMail, AccountPorts, AccountSnapshot, EmailChangeApplied, FlowError, NormalizedEmail,
    WallClock,
};

const ACTIVATION: VerificationPurpose = VerificationPurpose::new("account.activation");
const PASSWORD_RESET: VerificationPurpose = VerificationPurpose::new("account.password_reset");
const EMAIL_CHANGE: VerificationPurpose = VerificationPurpose::new("account.email_change");
const EMAIL_CODE: VerificationPurpose = VerificationPurpose::new("account.email_code");

/// Lifetimes and cooldowns of the account flows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccountFlowPolicy {
    /// How long an activation link stays valid.
    pub activation_ttl: Lifetime,
    /// How long a password-reset link stays valid.
    pub password_reset_ttl: Lifetime,
    /// How long an email-change link stays valid.
    pub email_change_ttl: Lifetime,
    /// Shape, lifetime and attempts of email sign-in codes.
    pub email_code: VerificationCodePolicy,
    /// Cooldown between activation mails to one address.
    pub activation_cooldown: Lifetime,
    /// Cooldown between password-reset requests for one address.
    pub password_reset_cooldown: Lifetime,
    /// Cooldown between email-change requests of one account.
    pub email_change_cooldown: Lifetime,
    /// Cooldown between sign-in codes to one address.
    pub email_code_cooldown: Lifetime,
}

impl Default for AccountFlowPolicy {
    /// Links live 24 hours (reset: 1 hour); codes follow
    /// [`VerificationCodePolicy::default`]; every cooldown is 60 seconds.
    fn default() -> Self {
        Self {
            activation_ttl: Lifetime::from_secs(24 * 60 * 60),
            password_reset_ttl: Lifetime::from_secs(60 * 60),
            email_change_ttl: Lifetime::from_secs(24 * 60 * 60),
            email_code: VerificationCodePolicy::default(),
            activation_cooldown: Lifetime::from_secs(60),
            password_reset_cooldown: Lifetime::from_secs(60),
            email_change_cooldown: Lifetime::from_secs(60),
            email_code_cooldown: Lifetime::from_secs(60),
        }
    }
}

/// A single-use link mailed to an account's own address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AccountLink {
    Activation,
    PasswordReset,
}

impl AccountLink {
    const fn purpose(self) -> VerificationPurpose {
        match self {
            Self::Activation => ACTIVATION,
            Self::PasswordReset => PASSWORD_RESET,
        }
    }

    const fn ttl(self, policy: &AccountFlowPolicy) -> Lifetime {
        match self {
            Self::Activation => policy.activation_ttl,
            Self::PasswordReset => policy.password_reset_ttl,
        }
    }

    /// The account state the link is sent for and confirmed in.
    const fn requires(self) -> Requirement {
        match self {
            Self::Activation => Requirement::Unconfirmed,
            Self::PasswordReset => Requirement::Confirmed,
        }
    }

    const fn mail<'a>(self, to: &'a NormalizedEmail, secret: &'a str) -> AccountMail<'a> {
        match self {
            Self::Activation => AccountMail::Activation { to, secret },
            Self::PasswordReset => AccountMail::PasswordReset { to, secret },
        }
    }
}

/// An anonymous request, answered before its account-dependent work runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AnonymousRequest {
    Link(AccountLink),
    EmailCode,
}

impl AnonymousRequest {
    const fn purpose(self) -> VerificationPurpose {
        match self {
            Self::Link(link) => link.purpose(),
            Self::EmailCode => EMAIL_CODE,
        }
    }

    const fn cooldown(self, policy: &AccountFlowPolicy) -> Lifetime {
        match self {
            Self::Link(AccountLink::Activation) => policy.activation_cooldown,
            Self::Link(AccountLink::PasswordReset) => policy.password_reset_cooldown,
            Self::EmailCode => policy.email_code_cooldown,
        }
    }

    const fn requires(self) -> Requirement {
        match self {
            Self::Link(link) => link.requires(),
            Self::EmailCode => Requirement::Confirmed,
        }
    }
}

/// An account read under its row lock, with its verification subject.
struct Locked<Id> {
    account: AccountSnapshot<Id>,
    subject: VerificationSubject,
}

/// The contact-verification and account-recovery kernel.
///
/// Owns the ordering, uniform responses, deferral, cooldowns, tokens and the
/// ownership rule; the product supplies its accounts and mail through
/// [`AccountPorts`]. Construct one at startup and share clones.
///
/// # Response rules
///
/// - **Anonymous requests** (activation resend, password reset, email code)
///   take a [`NormalizedEmail`] and return a [`DeferredRequest`] without
///   touching the database: the response is the same for every address, and
///   the request path does the same work whatever the account's state. The
///   product answers, then runs the deferred work (spawned task or job
///   queue), which decides the cooldown on the address and the eligibility
///   on the locked account row, and sends nothing when either refuses.
/// - **The authenticated caller's own account** (email change) gets typed
///   outcomes, including [`EmailChangeOutcome::CoolingDown`] for a
///   `429` with `Retry-After`.
/// - **Confirmations** by link or code return `None`/`Invalid` for every
///   kind of rejection.
///
/// # Ownership
///
/// Only an account's confirmed address owns it. A pending change reserves
/// nothing: requesting a change to an address that another account has
/// confirmed sends that address a notice instead of a link (the requester
/// sees the same outcome), and confirming a change re-checks ownership and
/// lets the product's unique constraint decide a race.
pub struct AccountFlows<P: AccountPorts> {
    inner: Arc<Inner<P>>,
}

impl<P: AccountPorts> Clone for AccountFlows<P> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<P: AccountPorts> std::fmt::Debug for AccountFlows<P> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AccountFlows")
            .field("policy", &self.inner.policy)
            .finish_non_exhaustive()
    }
}

struct Inner<P> {
    db: DatabaseConnection,
    ports: P,
    store: VerificationStore,
    hasher: PasswordHashRuntime,
    policy: AccountFlowPolicy,
    clock: WallClock,
}

/// Account-dependent work of an anonymous request, run after the response.
#[must_use = "the request does nothing until the deferred work runs"]
pub struct DeferredRequest<P: AccountPorts> {
    flows: AccountFlows<P>,
    request: AnonymousRequest,
    email: NormalizedEmail,
}

impl<P: AccountPorts> std::fmt::Debug for DeferredRequest<P> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DeferredRequest")
            .field("request", &self.request)
            .finish_non_exhaustive()
    }
}

impl<P: AccountPorts> DeferredRequest<P> {
    /// Runs the work in one transaction: the account locked by its address,
    /// the cooldown on the address (started for unknown addresses too), the
    /// account's eligibility, the token and the mail. Sends nothing when the
    /// address is cooling down, unknown or not eligible; never tells the
    /// caller which.
    ///
    /// # Errors
    ///
    /// Returns a [`FlowError`]; the transaction did not commit (cooldown
    /// start included) unless the error reports an unknown commit outcome.
    pub async fn run(self) -> Result<(), FlowError<P::Error>> {
        self.flows.run_deferred(self.request, &self.email).await
    }
}

/// Result of an email-change request or resend by the account itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum EmailChangeOutcome {
    /// A confirmation went to the new address, or (indistinguishably) a
    /// notice, because another account owns it.
    Requested,
    /// The account's email-change cooldown is running: answer `429` with
    /// `Retry-After`.
    CoolingDown {
        /// Whole seconds until the next request is accepted.
        retry_after_seconds: u64,
    },
    /// The new address is the account's current one.
    SameAddress,
    /// No change is pending (resend only).
    NothingPending,
    /// The account is missing, inactive or its current address is not
    /// confirmed yet.
    NotEligible,
}

/// Result of confirming an email change.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub enum EmailChangeConfirmation<Id> {
    /// The account's confirmed address changed; the previous address got a
    /// notice.
    Changed {
        /// The account.
        account: Id,
        /// The address before the change.
        previous_email: NormalizedEmail,
        /// The confirmed new address.
        new_email: NormalizedEmail,
    },
    /// The link is unknown, expired, used, superseded, or its account is not
    /// eligible.
    Invalid,
    /// Another account confirmed the address first. The link stays unused.
    AddressTaken,
}

/// What an email-change call asks for.
enum ChangeRequest {
    /// A change to this address.
    To(NormalizedEmail),
    /// The pending change again.
    Resend,
}

/// The address a token was sent to, read only from its record.
fn sent_to(record: &VerificationRecord) -> Option<NormalizedEmail> {
    record
        .target
        .as_ref()
        .and_then(|target| NormalizedEmail::parse(target.as_str()).ok())
}

impl<P: AccountPorts> AccountFlows<P> {
    /// A kernel over the product's writer connection, ports and password-hash
    /// runtime, with the system clock.
    #[must_use]
    pub fn new(
        db: DatabaseConnection,
        ports: P,
        hasher: PasswordHashRuntime,
        store: VerificationStore,
        policy: AccountFlowPolicy,
    ) -> Self {
        Self::with_clock(db, ports, hasher, store, policy, Utc::now)
    }

    /// As [`new`](Self::new) with an injected clock, for tests.
    #[must_use]
    pub fn with_clock(
        db: DatabaseConnection,
        ports: P,
        hasher: PasswordHashRuntime,
        store: VerificationStore,
        policy: AccountFlowPolicy,
        clock: impl Fn() -> DateTime<Utc> + Send + Sync + 'static,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                db,
                ports,
                store,
                hasher,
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

    /// The verification store the flows use, for periodic
    /// [`VerificationStore::delete_expired`].
    #[must_use]
    pub fn store(&self) -> &VerificationStore {
        &self.inner.store
    }

    fn now(&self) -> DateTime<Utc> {
        (self.inner.clock)()
    }

    /// Locks the account `id`.
    async fn lock(
        &self,
        txn: &DatabaseTransaction,
        id: &P::AccountId,
    ) -> Result<Option<Locked<P::AccountId>>, FlowError<P::Error>> {
        let Some(account) = self
            .inner
            .ports
            .lock_account(txn, id)
            .await
            .map_err(FlowError::Ports)?
        else {
            return Ok(None);
        };
        // One key per account: the locked account's own id, however the
        // caller spelled it.
        let subject = subject_of(&account.id)?;
        Ok(Some(Locked { account, subject }))
    }

    /// Sends the activation mail of a newly registered account, inside the
    /// product's registration transaction (after it created the account
    /// row), and starts the address's activation cooldown.
    ///
    /// # Errors
    ///
    /// Returns a [`FlowError`]; roll the registration back with it.
    pub async fn send_activation(
        &self,
        txn: &DatabaseTransaction,
        account: &AccountSnapshot<P::AccountId>,
    ) -> Result<(), FlowError<P::Error>> {
        let request = AnonymousRequest::Link(AccountLink::Activation);
        let now = self.now();
        let _ = self
            .try_start_cooldown(txn, request, &account.email, now)
            .await?;
        self.issue_link_and_mail(txn, AccountLink::Activation, account, now)
            .await
    }

    /// Anonymous: resends the activation mail of an unconfirmed account.
    pub fn request_activation(&self, email: NormalizedEmail) -> DeferredRequest<P> {
        self.defer(AnonymousRequest::Link(AccountLink::Activation), email)
    }

    /// Anonymous: mails a password-reset link to an active, confirmed
    /// account.
    pub fn request_password_reset(&self, email: NormalizedEmail) -> DeferredRequest<P> {
        self.defer(AnonymousRequest::Link(AccountLink::PasswordReset), email)
    }

    /// Anonymous: mails a sign-in code to an active, confirmed account.
    pub fn request_email_code(&self, email: NormalizedEmail) -> DeferredRequest<P> {
        self.defer(AnonymousRequest::EmailCode, email)
    }

    fn defer(&self, request: AnonymousRequest, email: NormalizedEmail) -> DeferredRequest<P> {
        DeferredRequest {
            flows: self.clone(),
            request,
            email,
        }
    }

    async fn try_start_cooldown(
        &self,
        txn: &DatabaseTransaction,
        request: AnonymousRequest,
        email: &NormalizedEmail,
        now: DateTime<Utc>,
    ) -> Result<CooldownDecision, FlowError<P::Error>> {
        Ok(self
            .inner
            .store
            .try_start_cooldown(
                txn,
                request.purpose(),
                &CooldownKey::new(email.as_str()),
                request.cooldown(&self.inner.policy),
                now,
            )
            .await?)
    }

    async fn run_deferred(
        &self,
        request: AnonymousRequest,
        email: &NormalizedEmail,
    ) -> Result<(), FlowError<P::Error>> {
        transact(
            &self.inner.db,
            async |txn| -> Result<(), Abort<P::Error, Infallible>> {
                // The account first, then the cooldown: the order of the
                // registration transaction (account row, then
                // `send_activation`'s cooldown) and of the email change, so
                // two of them never wait on each other.
                let account = self
                    .inner
                    .ports
                    .lock_account_by_email(txn, email)
                    .await
                    .map_err(Abort::ports)?;
                // Cooldown and token start after the lock wait, not before.
                let now = self.now();
                match self.try_start_cooldown(txn, request, email, now).await? {
                    CooldownDecision::CoolingDown { .. } => return Ok(()),
                    CooldownDecision::Allowed => {}
                }
                let Some(account) =
                    account.filter(|account| account.meets(request.requires(), email))
                else {
                    return Ok(());
                };
                match request {
                    AnonymousRequest::Link(link) => {
                        self.issue_link_and_mail(txn, link, &account, now).await?;
                    }
                    AnonymousRequest::EmailCode => {
                        let issued = self
                            .inner
                            .store
                            .issue_code(
                                txn,
                                EMAIL_CODE,
                                &email_code_subject(email)?,
                                Some(&code_target(email, &account)?),
                                self.inner.policy.email_code,
                                now,
                            )
                            .await?;
                        self.inner
                            .ports
                            .enqueue_mail(
                                txn,
                                AccountMail::EmailCode {
                                    to: email,
                                    code: issued.secret(),
                                },
                            )
                            .await
                            .map_err(Abort::ports)?;
                    }
                }
                Ok(())
            },
            |never| match never {},
        )
        .await
    }

    async fn issue_link_and_mail(
        &self,
        txn: &DatabaseTransaction,
        link: AccountLink,
        account: &AccountSnapshot<P::AccountId>,
        now: DateTime<Utc>,
    ) -> Result<(), FlowError<P::Error>> {
        let issued = self
            .inner
            .store
            .issue_link(
                txn,
                link.purpose(),
                &subject_of(&account.id)?,
                Some(&VerificationTarget::new(account.email.as_str())?),
                link.ttl(&self.inner.policy),
                now,
            )
            .await?;
        self.inner
            .ports
            .enqueue_mail(txn, link.mail(&account.email, issued.secret()))
            .await
            .map_err(FlowError::Ports)
    }

    /// Confirms an activation link. Returns the account, or `None` for every
    /// kind of rejection (unknown, expired, used or superseded link; an
    /// inactive account; an address that changed since the link was sent).
    ///
    /// # Errors
    ///
    /// Returns a [`FlowError`]; nothing was consumed, unless the error
    /// reports an unknown commit outcome.
    pub async fn confirm_activation(
        &self,
        secret: &str,
    ) -> Result<Option<P::AccountId>, FlowError<P::Error>> {
        self.confirm_link(AccountLink::Activation, secret, async |txn, account| {
            self.inner
                .ports
                .mark_email_verified(txn, &account.id)
                .await
                .map_err(FlowError::Ports)
        })
        .await
    }

    /// Confirms a password-reset link and sets `new_password` (validated by
    /// the product's password policy first). The product's
    /// [`AccountPorts::set_password_hash`] revokes sessions; the account's
    /// address gets [`AccountMail::PasswordChanged`]. Returns the account, or
    /// `None` for every kind of rejection.
    ///
    /// # Errors
    ///
    /// Returns a [`FlowError`]; nothing was consumed, unless the error
    /// reports an unknown commit outcome.
    pub async fn confirm_password_reset(
        &self,
        secret: &str,
        new_password: &str,
    ) -> Result<Option<P::AccountId>, FlowError<P::Error>> {
        // Hash only for a live link: an unknown secret costs no hash work.
        let Some(parsed) = LinkSecret::parse(secret) else {
            return Ok(None);
        };
        if self
            .inner
            .store
            .find_link(&self.inner.db, PASSWORD_RESET, &parsed, self.now())
            .await?
            .is_none()
        {
            return Ok(None);
        }
        let hash = self
            .inner
            .hasher
            .hash_password(new_password)
            .await
            .map_err(FlowError::Password)?;
        self.confirm_link(AccountLink::PasswordReset, secret, async |txn, account| {
            self.inner
                .ports
                .set_password_hash(txn, &account.id, &hash)
                .await
                .map_err(FlowError::Ports)?;
            self.inner
                .ports
                .enqueue_mail(txn, AccountMail::PasswordChanged { to: &account.email })
                .await
                .map_err(FlowError::Ports)
        })
        .await
    }

    /// Shared link confirmation for activation and reset: find the owner,
    /// lock the account, consume the very link found, check that the account
    /// still has the address the link was sent to in the state the link is
    /// for, then apply.
    async fn confirm_link<F>(
        &self,
        link: AccountLink,
        secret: &str,
        apply: F,
    ) -> Result<Option<P::AccountId>, FlowError<P::Error>>
    where
        F: AsyncFnOnce(
            &DatabaseTransaction,
            &AccountSnapshot<P::AccountId>,
        ) -> Result<(), FlowError<P::Error>>,
    {
        let Some(secret) = LinkSecret::parse(secret) else {
            return Ok(None);
        };
        let Some(found) = self
            .inner
            .store
            .find_link(&self.inner.db, link.purpose(), &secret, self.now())
            .await?
        else {
            return Ok(None);
        };
        let Ok(id) = found.subject().as_str().parse::<P::AccountId>() else {
            return Ok(None);
        };
        aster_forge_db::pause_point!("account_flows.link.before_confirm");
        transact(
            &self.inner.db,
            async |txn| {
                // Account row first, then the token: the same lock order as
                // issuance.
                let Some(Locked { account, .. }) = self.lock(txn, &id).await? else {
                    return Err(Abort::Rollback(None));
                };
                // Expiry is judged after the lock wait, not before it.
                let Some(record) = self
                    .inner
                    .store
                    .consume_link(txn, found, self.now())
                    .await?
                else {
                    return Err(Abort::Rollback(None));
                };
                if !sent_to(&record).is_some_and(|to| account.meets(link.requires(), &to)) {
                    return Err(Abort::Rollback(None));
                }
                apply(txn, &account).await?;
                Ok(Some(account.id))
            },
            |rejected| rejected,
        )
        .await
    }

    /// The authenticated account requests a change to `new_email`.
    ///
    /// Inside one transaction on the locked account: eligibility, the
    /// account's email-change cooldown, then either a confirmation link to
    /// the new address (stored as the token's target; the previous pending
    /// change is superseded) or, when another account has confirmed that
    /// address, a notice to it. Both report [`EmailChangeOutcome::Requested`].
    ///
    /// # Errors
    ///
    /// Returns a [`FlowError`] for infrastructure failures.
    pub async fn request_email_change(
        &self,
        account: &P::AccountId,
        new_email: NormalizedEmail,
    ) -> Result<EmailChangeOutcome, FlowError<P::Error>> {
        self.email_change(account, ChangeRequest::To(new_email))
            .await
    }

    /// Resends the confirmation of the account's pending change, under the
    /// same cooldown as a request.
    ///
    /// # Errors
    ///
    /// Returns a [`FlowError`].
    pub async fn resend_email_change(
        &self,
        account: &P::AccountId,
    ) -> Result<EmailChangeOutcome, FlowError<P::Error>> {
        self.email_change(account, ChangeRequest::Resend).await
    }

    async fn email_change(
        &self,
        id: &P::AccountId,
        request: ChangeRequest,
    ) -> Result<EmailChangeOutcome, FlowError<P::Error>> {
        transact(
            &self.inner.db,
            async |txn| -> Result<EmailChangeOutcome, Abort<P::Error, Infallible>> {
                let Some(Locked { account, subject }) = self.lock(txn, id).await? else {
                    return Ok(EmailChangeOutcome::NotEligible);
                };
                if !account.is(Requirement::Confirmed) {
                    return Ok(EmailChangeOutcome::NotEligible);
                }
                let now = self.now();
                let new_email = match request {
                    ChangeRequest::To(new_email) => new_email,
                    ChangeRequest::Resend => {
                        let pending = self
                            .inner
                            .store
                            .find_pending(txn, EMAIL_CHANGE, &subject, now)
                            .await?;
                        match pending.and_then(|pending| pending.target) {
                            None => return Ok(EmailChangeOutcome::NothingPending),
                            // Only a change requested from the account's
                            // current confirmed address is resent; one from
                            // an address the account no longer has is
                            // withdrawn and must be requested again (a
                            // resend would rebind it).
                            Some(target) if !requested_from(&target, &account.email) => {
                                let _ =
                                    self.inner.store.revoke(txn, EMAIL_CHANGE, &subject).await?;
                                return Ok(EmailChangeOutcome::NothingPending);
                            }
                            Some(target) => match NormalizedEmail::parse(target.as_str()) {
                                Ok(new_email) => new_email,
                                Err(_) => return Ok(EmailChangeOutcome::NothingPending),
                            },
                        }
                    }
                };
                if new_email == account.email {
                    return Ok(EmailChangeOutcome::SameAddress);
                }
                match self
                    .inner
                    .store
                    .try_start_cooldown(
                        txn,
                        EMAIL_CHANGE,
                        &CooldownKey::from(&subject),
                        self.inner.policy.email_change_cooldown,
                        now,
                    )
                    .await?
                {
                    CooldownDecision::CoolingDown {
                        retry_after_seconds,
                    } => {
                        return Ok(EmailChangeOutcome::CoolingDown {
                            retry_after_seconds,
                        });
                    }
                    CooldownDecision::Allowed => {}
                }
                let owner = self
                    .inner
                    .ports
                    .confirmed_owner(txn, &new_email)
                    .await
                    .map_err(Abort::ports)?;
                // The link's lifetime starts after the ownership lookup.
                let now = self.now();
                // Both branches leave the same pending change (visible to
                // `pending_email_change` and `resend_email_change`), so the
                // requester cannot tell an owned address from a free one. For
                // an owned address the link is never sent: its secret is
                // dropped here, the owner gets a notice instead, and the
                // confirmation's ownership re-check would refuse it anyway.
                let issued = self
                    .inner
                    .store
                    .issue_link(
                        txn,
                        EMAIL_CHANGE,
                        &subject,
                        // Bound to the address the change is requested from:
                        // confirming requires it unchanged.
                        Some(
                            &VerificationTarget::new(new_email.as_str())?
                                .with_binding(account.email.as_str())?,
                        ),
                        self.inner.policy.email_change_ttl,
                        now,
                    )
                    .await?;
                let mail = match owner {
                    Some(owner) if owner != account.id => {
                        AccountMail::EmailAddressInUse { to: &new_email }
                    }
                    Some(_) | None => AccountMail::EmailChangeConfirmation {
                        to: &new_email,
                        secret: issued.secret(),
                    },
                };
                self.inner
                    .ports
                    .enqueue_mail(txn, mail)
                    .await
                    .map_err(Abort::ports)?;
                Ok(EmailChangeOutcome::Requested)
            },
            |never| match never {},
        )
        .await
    }

    /// The account's pending email change, for display. Never the secret.
    ///
    /// # Errors
    ///
    /// Returns a [`FlowError`].
    pub async fn pending_email_change(
        &self,
        account: &P::AccountId,
    ) -> Result<Option<NormalizedEmail>, FlowError<P::Error>> {
        transact(
            &self.inner.db,
            async |txn| -> Result<_, Abort<P::Error, Infallible>> {
                let Some(Locked { account, subject }) = self.lock(txn, account).await? else {
                    return Ok(None);
                };
                let pending = self
                    .inner
                    .store
                    .find_pending(txn, EMAIL_CHANGE, &subject, self.now())
                    .await?;
                // Shown only while it could still be confirmed: requested from
                // the account's current confirmed address.
                Ok(pending
                    .filter(|pending| {
                        account.is(Requirement::Confirmed)
                            && pending
                                .target
                                .as_ref()
                                .is_some_and(|target| requested_from(target, &account.email))
                    })
                    .as_ref()
                    .and_then(sent_to))
            },
            |never| match never {},
        )
        .await
    }

    /// Withdraws the account's pending email change. Returns whether one was
    /// pending.
    ///
    /// # Errors
    ///
    /// Returns a [`FlowError`].
    pub async fn cancel_email_change(
        &self,
        account: &P::AccountId,
    ) -> Result<bool, FlowError<P::Error>> {
        // Under the account lock that requests and resends take, so a resend
        // cannot re-issue a link the caller just saw cancelled.
        transact(
            &self.inner.db,
            async |txn| -> Result<bool, Abort<P::Error, Infallible>> {
                let Some(Locked { subject, .. }) = self.lock(txn, account).await? else {
                    return Ok(false);
                };
                // Report only a live pending change; an expired leftover is
                // removed too, but was not pending.
                let pending = self
                    .inner
                    .store
                    .find_pending(txn, EMAIL_CHANGE, &subject, self.now())
                    .await?
                    .is_some();
                let _ = self.inner.store.revoke(txn, EMAIL_CHANGE, &subject).await?;
                Ok(pending)
            },
            |never| match never {},
        )
        .await
    }

    /// Confirms an email-change link: on the locked account, consumes the
    /// link, re-checks that no other account has confirmed the address and
    /// asks the product to apply it (its unique constraint decides a race
    /// with a registration or another confirmation). The previous address
    /// gets [`AccountMail::EmailChanged`]. The new address is read only from
    /// the link's server-side record.
    ///
    /// # Errors
    ///
    /// Returns a [`FlowError`]; nothing was consumed, unless the error
    /// reports an unknown commit outcome.
    pub async fn confirm_email_change(
        &self,
        secret: &str,
    ) -> Result<EmailChangeConfirmation<P::AccountId>, FlowError<P::Error>> {
        let Some(secret) = LinkSecret::parse(secret) else {
            return Ok(EmailChangeConfirmation::Invalid);
        };
        let Some(found) = self
            .inner
            .store
            .find_link(&self.inner.db, EMAIL_CHANGE, &secret, self.now())
            .await?
        else {
            return Ok(EmailChangeConfirmation::Invalid);
        };
        let Ok(id) = found.subject().as_str().parse::<P::AccountId>() else {
            return Ok(EmailChangeConfirmation::Invalid);
        };
        aster_forge_db::pause_point!("account_flows.email_change.before_confirm");
        transact(
            &self.inner.db,
            async |txn| {
                let Some(Locked { account, .. }) = self.lock(txn, &id).await? else {
                    return Err(Abort::Rollback(EmailChangeConfirmation::Invalid));
                };
                let Some(target) = self
                    .inner
                    .store
                    .consume_link(txn, found, self.now())
                    .await?
                    .and_then(|record| record.target)
                else {
                    return Err(Abort::Rollback(EmailChangeConfirmation::Invalid));
                };
                // The account's confirmed address must still be the one the
                // change was requested from.
                if !account.is(Requirement::Confirmed) || !requested_from(&target, &account.email) {
                    return Err(Abort::Rollback(EmailChangeConfirmation::Invalid));
                }
                let Ok(new_email) = NormalizedEmail::parse(target.as_str()) else {
                    return Err(Abort::Rollback(EmailChangeConfirmation::Invalid));
                };
                let owner = self
                    .inner
                    .ports
                    .confirmed_owner(txn, &new_email)
                    .await
                    .map_err(Abort::ports)?;
                if owner.is_some_and(|owner| owner != account.id) {
                    return Err(Abort::Rollback(EmailChangeConfirmation::AddressTaken));
                }
                match self
                    .inner
                    .ports
                    .change_email(txn, &account.id, &new_email)
                    .await
                    .map_err(Abort::ports)?
                {
                    EmailChangeApplied::AddressTaken => {
                        return Err(Abort::Rollback(EmailChangeConfirmation::AddressTaken));
                    }
                    EmailChangeApplied::Changed => {}
                }
                self.inner
                    .ports
                    .enqueue_mail(
                        txn,
                        AccountMail::EmailChanged {
                            to: &account.email,
                            new_email: &new_email,
                        },
                    )
                    .await
                    .map_err(Abort::ports)?;
                Ok(EmailChangeConfirmation::Changed {
                    account: account.id,
                    previous_email: account.email,
                    new_email,
                })
            },
            |rejected| rejected,
        )
        .await
    }

    /// Checks a sign-in code for `email`. Returns the account, or `None` for
    /// every kind of rejection (malformed code, unknown address, ineligible
    /// account, wrong, expired, used or exhausted code). A miss spends one of
    /// the code's attempts and is committed.
    ///
    /// The work is the same whatever the address: the account lookup and the
    /// code check (keyed by the address, one read and one fenced write) both
    /// run for every request, known address or not.
    ///
    /// # Errors
    ///
    /// Returns a [`FlowError`].
    pub async fn verify_email_code(
        &self,
        email: &NormalizedEmail,
        code: &str,
    ) -> Result<Option<P::AccountId>, FlowError<P::Error>> {
        transact(
            &self.inner.db,
            async |txn| {
                let account = self
                    .inner
                    .ports
                    .lock_account_by_email(txn, email)
                    .await
                    .map_err(Abort::ports)?;
                // A miss spends an attempt and is committed; a match is
                // consumed only when the account may sign in, otherwise rolled
                // back so the code stays usable if the account recovers.
                let record = self
                    .inner
                    .store
                    .consume_code(
                        txn,
                        EMAIL_CODE,
                        &email_code_subject(email)?,
                        code,
                        self.now(),
                    )
                    .await?;
                match (account, record) {
                    (_, None) => Ok(None),
                    (Some(account), Some(record))
                        if issued_to(&record, email, &account)?
                            && account.meets(Requirement::Confirmed, email) =>
                    {
                        Ok(Some(account.id))
                    }
                    (Some(_) | None, Some(_)) => Err(Abort::Rollback(None)),
                }
            },
            |rejected| rejected,
        )
        .await
    }
}

/// The subject sign-in codes are issued to: the address, hashed so any
/// address fits a subject. Codes belong to the address, so checking one
/// costs the same whether an account has it or not.
fn email_code_subject<E>(email: &NormalizedEmail) -> Result<VerificationSubject, FlowError<E>> {
    Ok(VerificationSubject::new(format!(
        "email:{}",
        aster_forge_crypto::sha256_hex(email.as_str().as_bytes())
    ))?)
}

/// The target of a sign-in code: the address it is mailed to, bound to the
/// account it was issued for.
fn code_target<Id: std::fmt::Display + std::str::FromStr + PartialEq, E>(
    email: &NormalizedEmail,
    account: &AccountSnapshot<Id>,
) -> Result<VerificationTarget, FlowError<E>> {
    Ok(VerificationTarget::new(email.as_str())?.with_binding(subject_of(&account.id)?.as_str())?)
}

/// Whether the code `record` was issued to `email` for `account`: a code
/// outlives no change of the address's owner, even to another eligible
/// account.
fn issued_to<Id: std::fmt::Display + std::str::FromStr + PartialEq, E>(
    record: &VerificationRecord,
    email: &NormalizedEmail,
    account: &AccountSnapshot<Id>,
) -> Result<bool, FlowError<E>> {
    let Some(target) = &record.target else {
        return Ok(false);
    };
    Ok(target.as_str() == email.as_str()
        && target.binding() == Some(subject_of(&account.id)?.as_str()))
}

/// Whether an email-change token was requested from `current`, the
/// account's confirmed address now.
fn requested_from(target: &VerificationTarget, current: &NormalizedEmail) -> bool {
    target.binding() == Some(current.as_str())
}
