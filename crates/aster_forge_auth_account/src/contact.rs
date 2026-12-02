//! Contact verification and account recovery: activation, password reset,
//! email change and email sign-in codes.

use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use aster_forge_auth::PasswordHashRuntime;
use aster_forge_db::transaction::with_transaction;
use aster_forge_db::verification::{
    CooldownDecision, MAX_VERIFICATION_DURATION, VerificationCodePolicy, VerificationPurpose,
    VerificationRecord, VerificationStore, VerificationSubject, VerificationTarget,
};
use chrono::{DateTime, Utc};
use sea_orm::{DatabaseConnection, DatabaseTransaction};

use crate::error::TxError;
use crate::{
    AccountMail, AccountPorts, AccountSnapshot, EmailChangeApplied, FlowError, InvalidEmail,
    InvalidPolicy,
};

/// Verification purpose of activation links.
pub const ACTIVATION: VerificationPurpose = VerificationPurpose::new("account.activation");
/// Verification purpose of password-reset links.
pub const PASSWORD_RESET: VerificationPurpose = VerificationPurpose::new("account.password_reset");
/// Verification purpose of email-change links.
pub const EMAIL_CHANGE: VerificationPurpose = VerificationPurpose::new("account.email_change");
/// Verification purpose of email sign-in codes.
pub const EMAIL_CODE: VerificationPurpose = VerificationPurpose::new("account.email_code");

/// Lifetimes and cooldowns of the account flows. Every duration is between
/// one second and 30 days.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccountFlowPolicy {
    /// How long an activation link stays valid.
    pub activation_ttl: Duration,
    /// How long a password-reset link stays valid.
    pub password_reset_ttl: Duration,
    /// How long an email-change link stays valid.
    pub email_change_ttl: Duration,
    /// Shape, lifetime and attempts of email sign-in codes.
    pub email_code: VerificationCodePolicy,
    /// Cooldown between activation mails to one address.
    pub activation_cooldown: Duration,
    /// Cooldown between password-reset requests for one address.
    pub password_reset_cooldown: Duration,
    /// Cooldown between email-change requests of one account.
    pub email_change_cooldown: Duration,
    /// Cooldown between sign-in codes to one address.
    pub email_code_cooldown: Duration,
}

impl Default for AccountFlowPolicy {
    /// Links live 24 hours (reset: 1 hour); codes follow
    /// [`VerificationCodePolicy::default`]; every cooldown is 60 seconds.
    fn default() -> Self {
        Self {
            activation_ttl: Duration::from_hours(24),
            password_reset_ttl: Duration::from_hours(1),
            email_change_ttl: Duration::from_hours(24),
            email_code: VerificationCodePolicy::default(),
            activation_cooldown: Duration::from_mins(1),
            password_reset_cooldown: Duration::from_mins(1),
            email_change_cooldown: Duration::from_mins(1),
            email_code_cooldown: Duration::from_mins(1),
        }
    }
}

impl AccountFlowPolicy {
    fn validate(&self) -> Result<(), InvalidPolicy> {
        for (field, duration) in [
            ("activation_ttl", self.activation_ttl),
            ("password_reset_ttl", self.password_reset_ttl),
            ("email_change_ttl", self.email_change_ttl),
            ("activation_cooldown", self.activation_cooldown),
            ("password_reset_cooldown", self.password_reset_cooldown),
            ("email_change_cooldown", self.email_change_cooldown),
            ("email_code_cooldown", self.email_code_cooldown),
        ] {
            if duration < Duration::from_secs(1) || duration > MAX_VERIFICATION_DURATION {
                return Err(InvalidPolicy { field });
            }
        }
        Ok(())
    }
}

type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

/// The contact-verification and account-recovery kernel.
///
/// Owns the ordering, uniform responses, deferral, cooldowns, tokens and the
/// ownership rule; the product supplies its accounts and mail through
/// [`AccountPorts`]. Construct one at startup and share clones.
///
/// # Response rules
///
/// - **Anonymous requests** (activation resend, password reset, email code)
///   validate and normalize the address, then return a [`DeferredRequest`]
///   without touching the database: the response is the same for every
///   well-formed address, and the request path does the same work whatever
///   the account's state. The product answers, then runs the deferred work
///   (spawned task or job queue), which decides the cooldown on the address
///   and the eligibility on the locked account row, and sends nothing when
///   either refuses.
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
    clock: Clock,
}

/// Account-dependent work of an anonymous request, run after the response.
#[must_use = "the request does nothing until the deferred work runs"]
pub struct DeferredRequest<P: AccountPorts> {
    flows: AccountFlows<P>,
    kind: DeferredKind,
    email: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeferredKind {
    Activation,
    PasswordReset,
    EmailCode,
}

impl<P: AccountPorts> std::fmt::Debug for DeferredRequest<P> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DeferredRequest")
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

impl<P: AccountPorts> DeferredRequest<P> {
    /// Runs the work in one transaction: the cooldown on the address, the
    /// locked account's eligibility, the token and the mail. Sends nothing
    /// when the address is cooling down, unknown or not eligible; never tells
    /// the caller which.
    ///
    /// # Errors
    ///
    /// Returns a [`FlowError`]; the transaction did not commit (cooldown
    /// start included) unless the error reports an unknown commit outcome.
    pub async fn run(self) -> Result<(), FlowError<P::Error>> {
        self.flows.run_deferred(self.kind, &self.email).await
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
        previous_email: String,
        /// The confirmed new address.
        new_email: String,
    },
    /// The link is unknown, expired, used, superseded, or its account is not
    /// eligible.
    Invalid,
    /// Another account confirmed the address first. The link stays unused.
    AddressTaken,
}

impl<P: AccountPorts> AccountFlows<P> {
    /// A kernel over the product's writer connection, ports and password-hash
    /// runtime, with the system clock.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidPolicy`] naming a duration outside one second to 30
    /// days.
    pub fn new(
        db: DatabaseConnection,
        ports: P,
        hasher: PasswordHashRuntime,
        policy: AccountFlowPolicy,
    ) -> Result<Self, InvalidPolicy> {
        Self::with_clock(db, ports, hasher, policy, Utc::now)
    }

    /// As [`new`](Self::new) with an injected clock, for tests.
    ///
    /// # Errors
    ///
    /// As [`new`](Self::new).
    pub fn with_clock(
        db: DatabaseConnection,
        ports: P,
        hasher: PasswordHashRuntime,
        policy: AccountFlowPolicy,
        clock: impl Fn() -> DateTime<Utc> + Send + Sync + 'static,
    ) -> Result<Self, InvalidPolicy> {
        policy.validate()?;
        Ok(Self {
            inner: Arc::new(Inner {
                db,
                ports,
                store: VerificationStore::new(),
                hasher,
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

    /// The verification store the flows use, for periodic
    /// [`VerificationStore::delete_expired`].
    #[must_use]
    pub fn store(&self) -> &VerificationStore {
        &self.inner.store
    }

    fn now(&self) -> DateTime<Utc> {
        (self.inner.clock)()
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
        let now = self.now();
        let _ = self
            .inner
            .store
            .try_start_cooldown(
                txn,
                ACTIVATION,
                &account.email,
                self.inner.policy.activation_cooldown,
                now,
            )
            .await?;
        self.issue_link_and_mail(txn, ACTIVATION, account, &account.email, now)
            .await
    }

    /// Anonymous: resends the activation mail of an unconfirmed account.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidEmail`] for a malformed address only.
    pub fn request_activation(&self, email: &str) -> Result<DeferredRequest<P>, InvalidEmail> {
        self.defer(DeferredKind::Activation, email)
    }

    /// Anonymous: mails a password-reset link to an active, confirmed
    /// account.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidEmail`] for a malformed address only.
    pub fn request_password_reset(&self, email: &str) -> Result<DeferredRequest<P>, InvalidEmail> {
        self.defer(DeferredKind::PasswordReset, email)
    }

    /// Anonymous: mails a sign-in code to an active, confirmed account.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidEmail`] for a malformed address only.
    pub fn request_email_code(&self, email: &str) -> Result<DeferredRequest<P>, InvalidEmail> {
        self.defer(DeferredKind::EmailCode, email)
    }

    fn defer(&self, kind: DeferredKind, email: &str) -> Result<DeferredRequest<P>, InvalidEmail> {
        let email =
            aster_forge_validation::email::normalize_email(email).map_err(|_| InvalidEmail)?;
        Ok(DeferredRequest {
            flows: self.clone(),
            kind,
            email,
        })
    }

    async fn run_deferred(
        &self,
        kind: DeferredKind,
        email: &str,
    ) -> Result<(), FlowError<P::Error>> {
        let (purpose, cooldown) = match kind {
            DeferredKind::Activation => (ACTIVATION, self.inner.policy.activation_cooldown),
            DeferredKind::PasswordReset => {
                (PASSWORD_RESET, self.inner.policy.password_reset_cooldown)
            }
            DeferredKind::EmailCode => (EMAIL_CODE, self.inner.policy.email_code_cooldown),
        };
        let now = self.now();
        let result: Result<(), TxError<P::Error, Infallible>> =
            with_transaction(&self.inner.db, async |txn| {
                if let CooldownDecision::CoolingDown { .. } = self
                    .inner
                    .store
                    .try_start_cooldown(txn, purpose, email, cooldown, now)
                    .await?
                {
                    return Ok(());
                }
                let Some(account) = self
                    .inner
                    .ports
                    .lock_account_by_email(txn, email)
                    .await
                    .map_err(ports_error)?
                else {
                    return Ok(());
                };
                let eligible = account.active
                    && account.email == email
                    && match kind {
                        DeferredKind::Activation => !account.email_verified,
                        DeferredKind::PasswordReset | DeferredKind::EmailCode => {
                            account.email_verified
                        }
                    };
                if !eligible {
                    return Ok(());
                }
                // The token's lifetime starts after the lock wait, not before.
                let now = self.now();
                match kind {
                    DeferredKind::Activation | DeferredKind::PasswordReset => self
                        .issue_link_and_mail(txn, purpose, &account, email, now)
                        .await
                        .map_err(TxError::Flow),
                    DeferredKind::EmailCode => {
                        let subject = subject_of(&account.id).map_err(TxError::Flow)?;
                        let issued = self
                            .inner
                            .store
                            .issue_code(
                                txn,
                                EMAIL_CODE,
                                &subject,
                                Some(&target_of(email)?),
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
                            .map_err(ports_error)
                    }
                }
            })
            .await;
        result.map_err(TxError::into_flow)
    }

    async fn issue_link_and_mail(
        &self,
        txn: &DatabaseTransaction,
        purpose: VerificationPurpose,
        account: &AccountSnapshot<P::AccountId>,
        to: &str,
        now: DateTime<Utc>,
    ) -> Result<(), FlowError<P::Error>> {
        let ttl = self.ttl_of(purpose);
        let subject = subject_of(&account.id)?;
        let target = VerificationTarget::new(to).map_err(FlowError::Verification)?;
        let issued = self
            .inner
            .store
            .issue_link(txn, purpose, &subject, Some(&target), ttl, now)
            .await?;
        let secret = issued.secret();
        let mail = if purpose == ACTIVATION {
            AccountMail::Activation { to, secret }
        } else if purpose == PASSWORD_RESET {
            AccountMail::PasswordReset { to, secret }
        } else {
            AccountMail::EmailChangeConfirmation { to, secret }
        };
        self.inner
            .ports
            .enqueue_mail(txn, mail)
            .await
            .map_err(FlowError::Ports)
    }

    /// Issues the email-change link to `new_email`, bound to the account's
    /// current confirmed address (confirming it requires that address
    /// unchanged), and returns its secret for the caller to mail or drop.
    async fn issue_email_change_link(
        &self,
        txn: &DatabaseTransaction,
        account: &AccountSnapshot<P::AccountId>,
        new_email: &str,
        now: DateTime<Utc>,
    ) -> Result<String, FlowError<P::Error>> {
        let subject = subject_of(&account.id)?;
        let target = VerificationTarget::new(new_email)
            .and_then(|target| target.with_binding(account.email.clone()))
            .map_err(FlowError::Verification)?;
        let issued = self
            .inner
            .store
            .issue_link(
                txn,
                EMAIL_CHANGE,
                &subject,
                Some(&target),
                self.inner.policy.email_change_ttl,
                now,
            )
            .await?;
        Ok(issued.into_secret())
    }

    fn ttl_of(&self, purpose: VerificationPurpose) -> Duration {
        let policy = &self.inner.policy;
        if purpose == ACTIVATION {
            policy.activation_ttl
        } else if purpose == PASSWORD_RESET {
            policy.password_reset_ttl
        } else {
            policy.email_change_ttl
        }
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
        self.confirm_link(ACTIVATION, secret, async |txn, account, _record| {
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
        if self
            .inner
            .store
            .find_link(&self.inner.db, PASSWORD_RESET, secret, self.now())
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
        self.confirm_link(PASSWORD_RESET, secret, async |txn, account, _record| {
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
    /// lock the account, consume, check that the account is active and still
    /// has the address the link was sent to (and, for a reset, that it is
    /// confirmed; for activation, that it is not yet), then apply.
    async fn confirm_link<F>(
        &self,
        purpose: VerificationPurpose,
        secret: &str,
        apply: F,
    ) -> Result<Option<P::AccountId>, FlowError<P::Error>>
    where
        F: AsyncFnOnce(
            &DatabaseTransaction,
            &AccountSnapshot<P::AccountId>,
            &VerificationRecord,
        ) -> Result<(), FlowError<P::Error>>,
    {
        let now = self.now();
        let Some(pending) = self
            .inner
            .store
            .find_link(&self.inner.db, purpose, secret, now)
            .await?
        else {
            return Ok(None);
        };
        let Ok(id) = pending.subject.as_str().parse::<P::AccountId>() else {
            return Ok(None);
        };
        let result: Result<P::AccountId, TxError<P::Error, ()>> =
            with_transaction(&self.inner.db, async |txn| {
                // Account row first, then the token: the same lock order as
                // issuance.
                let account = self
                    .inner
                    .ports
                    .lock_account(txn, &id)
                    .await
                    .map_err(ports_error)?
                    .ok_or(TxError::Rollback(()))?;
                // Expiry is judged after the lock wait, not before it.
                let now = self.now();
                let record = self
                    .inner
                    .store
                    .consume_link(txn, purpose, secret, now)
                    .await?
                    .ok_or(TxError::Rollback(()))?;
                let state_ok = if purpose == ACTIVATION {
                    !account.email_verified
                } else {
                    account.email_verified
                };
                if record.subject != pending.subject
                    || !account.active
                    || !state_ok
                    || record.target.as_ref().map(VerificationTarget::as_str)
                        != Some(account.email.as_str())
                {
                    return Err(TxError::Rollback(()));
                }
                apply(txn, &account, &record).await.map_err(TxError::Flow)?;
                Ok(account.id)
            })
            .await;
        match result {
            Ok(id) => Ok(Some(id)),
            Err(TxError::Rollback(())) => Ok(None),
            Err(TxError::Flow(error)) => Err(error),
        }
    }

    /// The authenticated account requests a change to `new_email`.
    ///
    /// Inside one transaction on the locked account: eligibility, the
    /// account's email-change cooldown, then either a confirmation link to
    /// the new address (stored as the token's target; the previous pending
    /// change is superseded) or, when another account has confirmed that
    /// address, a notice to it and the previous pending change withdrawn.
    /// Both report [`EmailChangeOutcome::Requested`].
    ///
    /// A malformed address is `Ok(Err(InvalidEmail))`, checked before any
    /// database work.
    ///
    /// # Errors
    ///
    /// Returns a [`FlowError`] for infrastructure failures.
    pub async fn request_email_change(
        &self,
        account: &P::AccountId,
        new_email: &str,
    ) -> Result<Result<EmailChangeOutcome, InvalidEmail>, FlowError<P::Error>> {
        let Ok(new_email) = aster_forge_validation::email::normalize_email(new_email) else {
            return Ok(Err(InvalidEmail));
        };
        self.email_change(account, Some(new_email)).await.map(Ok)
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
        self.email_change(account, None).await
    }

    async fn email_change(
        &self,
        id: &P::AccountId,
        requested: Option<String>,
    ) -> Result<EmailChangeOutcome, FlowError<P::Error>> {
        let result: Result<EmailChangeOutcome, TxError<P::Error, Infallible>> =
            with_transaction(&self.inner.db, async |txn| {
                let Some(account) = self
                    .inner
                    .ports
                    .lock_account(txn, id)
                    .await
                    .map_err(ports_error)?
                else {
                    return Ok(EmailChangeOutcome::NotEligible);
                };
                if !account.active || !account.email_verified {
                    return Ok(EmailChangeOutcome::NotEligible);
                }
                // One key per account: the locked account's own id, however
                // the caller spelled it.
                let subject = subject_of(&account.id).map_err(TxError::Flow)?;
                let now = self.now();
                let new_email = match requested {
                    Some(new_email) => new_email,
                    None => match self
                        .inner
                        .store
                        .find_pending(txn, EMAIL_CHANGE, &subject, now)
                        .await?
                        .and_then(|pending| pending.target)
                    {
                        // Only a change requested from the account's current
                        // confirmed address is resent; one from an address
                        // the account no longer has is withdrawn and must be
                        // requested again (a resend would rebind it).
                        Some(target) if target.binding() == Some(account.email.as_str()) => {
                            target.into_inner()
                        }
                        Some(_) => {
                            let _ = self.inner.store.revoke(txn, EMAIL_CHANGE, &subject).await?;
                            return Ok(EmailChangeOutcome::NothingPending);
                        }
                        None => return Ok(EmailChangeOutcome::NothingPending),
                    },
                };
                if new_email == account.email {
                    return Ok(EmailChangeOutcome::SameAddress);
                }
                if let CooldownDecision::CoolingDown {
                    retry_after_seconds,
                } = self
                    .inner
                    .store
                    .try_start_cooldown(
                        txn,
                        EMAIL_CHANGE,
                        subject.as_str(),
                        self.inner.policy.email_change_cooldown,
                        now,
                    )
                    .await?
                {
                    return Ok(EmailChangeOutcome::CoolingDown {
                        retry_after_seconds,
                    });
                }
                let confirmed_by = self
                    .inner
                    .ports
                    .confirmed_owner(txn, &new_email)
                    .await
                    .map_err(ports_error)?;
                // Both branches leave the same pending change (visible to
                // `pending_email_change` and `resend_email_change`), so the
                // requester cannot tell an owned address from a free one. For
                // an owned address the link is never sent: its secret is
                // dropped here, the owner gets a notice instead, and the
                // confirmation's ownership re-check would refuse it anyway.
                let owned = confirmed_by.is_some_and(|owner| owner != account.id);
                let secret = self
                    .issue_email_change_link(txn, &account, &new_email, now)
                    .await
                    .map_err(TxError::Flow)?;
                let mail = if owned {
                    AccountMail::EmailAddressInUse { to: &new_email }
                } else {
                    AccountMail::EmailChangeConfirmation {
                        to: &new_email,
                        secret: &secret,
                    }
                };
                self.inner
                    .ports
                    .enqueue_mail(txn, mail)
                    .await
                    .map_err(ports_error)?;
                Ok(EmailChangeOutcome::Requested)
            })
            .await;
        result.map_err(TxError::into_flow)
    }

    /// The account's pending email change, for display. Never the secret.
    ///
    /// # Errors
    ///
    /// Returns a [`FlowError`].
    pub async fn pending_email_change(
        &self,
        account: &P::AccountId,
    ) -> Result<Option<String>, FlowError<P::Error>> {
        let result: Result<Option<String>, TxError<P::Error, Infallible>> =
            with_transaction(&self.inner.db, async |txn| {
                let Some(snapshot) = self
                    .inner
                    .ports
                    .lock_account(txn, account)
                    .await
                    .map_err(ports_error)?
                else {
                    return Ok(None);
                };
                let subject = subject_of(&snapshot.id).map_err(TxError::Flow)?;
                Ok(self
                    .inner
                    .store
                    .find_pending(txn, EMAIL_CHANGE, &subject, self.now())
                    .await?
                    .and_then(|pending| pending.target)
                    .map(VerificationTarget::into_inner))
            })
            .await;
        result.map_err(TxError::into_flow)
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
        let result: Result<bool, TxError<P::Error, Infallible>> =
            with_transaction(&self.inner.db, async |txn| {
                let Some(snapshot) = self
                    .inner
                    .ports
                    .lock_account(txn, account)
                    .await
                    .map_err(ports_error)?
                else {
                    return Ok(false);
                };
                let subject = subject_of(&snapshot.id).map_err(TxError::Flow)?;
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
            })
            .await;
        result.map_err(TxError::into_flow)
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
        let now = self.now();
        let Some(pending) = self
            .inner
            .store
            .find_link(&self.inner.db, EMAIL_CHANGE, secret, now)
            .await?
        else {
            return Ok(EmailChangeConfirmation::Invalid);
        };
        let Ok(id) = pending.subject.as_str().parse::<P::AccountId>() else {
            return Ok(EmailChangeConfirmation::Invalid);
        };
        aster_forge_db::pause_point!("account_flows.email_change.before_confirm");
        let result: Result<EmailChangeConfirmation<P::AccountId>, TxError<P::Error, bool>> =
            with_transaction(&self.inner.db, async |txn| {
                let account = self
                    .inner
                    .ports
                    .lock_account(txn, &id)
                    .await
                    .map_err(ports_error)?
                    .ok_or(TxError::Rollback(false))?;
                let now = self.now();
                let record = self
                    .inner
                    .store
                    .consume_link(txn, EMAIL_CHANGE, secret, now)
                    .await?
                    .ok_or(TxError::Rollback(false))?;
                let Some(target) = record.target else {
                    return Err(TxError::Rollback(false));
                };
                // The account's confirmed address must still be the one the
                // change was requested from.
                if target.binding() != Some(account.email.as_str()) {
                    return Err(TxError::Rollback(false));
                }
                let new_email = target.into_inner();
                if record.subject != pending.subject || !account.active || !account.email_verified {
                    return Err(TxError::Rollback(false));
                }
                let owner = self
                    .inner
                    .ports
                    .confirmed_owner(txn, &new_email)
                    .await
                    .map_err(ports_error)?;
                if owner.is_some_and(|owner| owner != account.id) {
                    return Err(TxError::Rollback(true));
                }
                if self
                    .inner
                    .ports
                    .change_email(txn, &account.id, &new_email)
                    .await
                    .map_err(ports_error)?
                    == EmailChangeApplied::AddressTaken
                {
                    return Err(TxError::Rollback(true));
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
                    .map_err(ports_error)?;
                Ok(EmailChangeConfirmation::Changed {
                    account: account.id,
                    previous_email: account.email,
                    new_email,
                })
            })
            .await;
        match result {
            Ok(confirmation) => Ok(confirmation),
            Err(TxError::Rollback(true)) => Ok(EmailChangeConfirmation::AddressTaken),
            Err(TxError::Rollback(false)) => Ok(EmailChangeConfirmation::Invalid),
            Err(TxError::Flow(error)) => Err(error),
        }
    }

    /// Checks a sign-in code for `email`. Returns the account, or `None` for
    /// every kind of rejection (malformed address or code, unknown address,
    /// ineligible account, wrong, expired, used or exhausted code). A miss
    /// spends one of the code's attempts and is committed.
    ///
    /// # Errors
    ///
    /// Returns a [`FlowError`].
    pub async fn verify_email_code(
        &self,
        email: &str,
        code: &str,
    ) -> Result<Option<P::AccountId>, FlowError<P::Error>> {
        let Ok(email) = aster_forge_validation::email::normalize_email(email) else {
            return Ok(None);
        };
        let result: Result<Option<P::AccountId>, TxError<P::Error, ()>> =
            with_transaction(&self.inner.db, async |txn| {
                let Some(account) = self
                    .inner
                    .ports
                    .lock_account_by_email(txn, &email)
                    .await
                    .map_err(ports_error)?
                else {
                    return Ok(None);
                };
                let subject = subject_of(&account.id).map_err(TxError::Flow)?;
                let now = self.now();
                // A miss spends an attempt and is committed; a match is
                // consumed only when the account may sign in, otherwise rolled
                // back so the code stays usable if the account recovers.
                let Some(record) = self
                    .inner
                    .store
                    .consume_code(txn, EMAIL_CODE, &subject, code, now)
                    .await?
                else {
                    return Ok(None);
                };
                let eligible = record.target.as_ref().map(VerificationTarget::as_str)
                    == Some(email.as_str())
                    && account.active
                    && account.email_verified
                    && account.email == email;
                if !eligible {
                    return Err(TxError::Rollback(()));
                }
                Ok(Some(account.id))
            })
            .await;
        match result {
            Ok(account) => Ok(account),
            Err(TxError::Rollback(())) => Ok(None),
            Err(TxError::Flow(error)) => Err(error),
        }
    }
}

fn ports_error<E, R>(error: E) -> TxError<E, R> {
    TxError::Flow(FlowError::Ports(error))
}

fn subject_of<Id: std::fmt::Display, E>(id: &Id) -> Result<VerificationSubject, FlowError<E>> {
    VerificationSubject::new(id.to_string()).map_err(|_| FlowError::InvalidAccountId)
}

fn target_of<E, R>(email: &str) -> Result<VerificationTarget, TxError<E, R>> {
    VerificationTarget::new(email).map_err(|error| TxError::Flow(FlowError::Verification(error)))
}
