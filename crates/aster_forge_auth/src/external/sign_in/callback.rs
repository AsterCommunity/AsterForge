//! Deciding a callback with the profile the driver returned: [`ExternalFlows::finish_callback`].

use crate::accounts::lifecycle::{Live, Reason, SessionOrigin};
use crate::accounts::{AccountLock, sign_in_refusal};
use crate::browser::SourceChecked;
use crate::sign_in::FirstFactor;
use crate::stage::{Holder, Identity, NoAccount, Open, Provider};
use crate::{AuthConnection, AuthTxn};
use aster_forge_db::transaction::{Attempt, with_transaction_retrying};
use aster_forge_validation::email::NormalizedEmail;

use super::policy::{AccountCreation, MailAvailability, ProviderPolicy};
use super::start::{LoginCallback, random_token};
use super::{ExternalFlowError, ExternalFlows, ExternalHooks};
use crate::cookies::Answered;
use crate::external::store::flows::{FlowHash, FlowLifetime, LoginFlow, PendingIdentity};
use crate::external::store::identities::link::{ProfileSnapshot, SignIn};
use crate::external::store::{ExternalIdentity, IdentityNamespace, IdentitySubject};
use aster_forge_external_auth::flow::Evidence;
use aster_forge_external_auth::flow::ExternalAuthProfile;

/// How long a pending flow (linking, the mail step) waits: 15 minutes.
const PENDING_FLOW_SECS: u32 = 900;

// A pending flow's first lifetime stays within the cap its extensions keep to, which the
// browser's cookie covers (its `Max-Age`, `COOKIE_MAX_AGE`).
const _: () = assert!(PENDING_FLOW_SECS <= super::mail_step::STEP_CAP_SECS);

/// A pending flow's public token: the mail step or the link page continues with it (K8), in the
/// browser that started the sign-in. `Debug` hides it.
#[derive(Clone, PartialEq, Eq)]
pub struct PendingLink(String);

impl PendingLink {
    /// The pending sign-in's public id as the browser brought it back (in the URL of the mail
    /// step, its mailed link or the link page); `None` when it isn't one. It authorizes nothing:
    /// every step checks the browser's cookie too.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        (value.len() == 64
            && value
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')))
        .then(|| Self(value.to_owned()))
    }

    /// The token, for the redirect to the mail step or the link page.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for PendingLink {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("PendingLink(..)")
    }
}

/// How a callback signed the account in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignedInHow {
    /// Through the identity already linked to it.
    Linked,
    /// The provider created the account in this callback.
    Created,
}

/// Why a callback signs nobody in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExternalRejection {
    /// The provider is gone or off.
    ProviderUnavailable,
    /// The address is outside the provider's domain list.
    DomainNotAllowed,
    /// The identity is linked through another provider.
    LinkedThroughAnotherProvider,
    /// The linked account is deleted, disabled or can't sign in: "account unavailable".
    AccountUnavailable,
    /// The instance takes no new accounts: also refuses a sign-in that would need the mail
    /// step, before a pending flow is stored.
    RegistrationClosed,
    /// The sign-in would need the mail step (the address is not vouched for, or the account is
    /// created after mail), but the instance has no mail configured. Nothing is stored or sent.
    MailUnavailable,
    /// No free username came of the provider's claims: "try again".
    TryAgain,
    /// The provider changed between the decision and its lock: "start again".
    ProviderChanged,
    /// The sign-in would continue (the link page, the mail step) but its callback was decided
    /// after the login flow's 10 minutes, the exchange with the provider having taken that long:
    /// "start again". Nothing was written. A continued sign-in begins within those 10 minutes, so
    /// the browser's cookie (its `Max-Age`, `COOKIE_MAX_AGE`)
    /// covers every step after it.
    LoginExpired,
}

/// What [`ExternalFlows::finish_callback`] decided. Only [`Self::SignedIn`] carries the proof
/// [`BrowserSessions::issue`](crate::browser::BrowserSessions::issue) takes; a pending sign-in or
/// a refusal has none. Each `compile_fail` has the twin below, with the same imports, which
/// compiles (on stable, rustdoc does not check the error code):
///
/// ```
/// use aster_forge_auth::browser::BrowserSessions;
/// use aster_forge_auth::external::sign_in::ExternalSignIn;
/// use aster_forge_auth::sessions::IssuedSession;
/// fn proof(answer: ExternalSignIn, browser: &BrowserSessions, issued: IssuedSession) {
///     if let ExternalSignIn::SignedIn { checked, .. } = answer {
///         let _ = browser.issue(checked, issued);
///     }
/// }
/// ```
///
/// ```compile_fail,E0026
/// use aster_forge_auth::external::sign_in::ExternalSignIn;
/// fn proof(answer: ExternalSignIn) {
///     if let ExternalSignIn::SignInToLink { checked, .. } = answer {}
/// }
/// ```
///
/// ```compile_fail,E0026
/// use aster_forge_auth::external::sign_in::ExternalSignIn;
/// fn proof(answer: ExternalSignIn) {
///     if let ExternalSignIn::VerificationRequired { checked, .. } = answer {}
/// }
/// ```
#[derive(Debug)]
#[must_use]
pub enum ExternalSignIn {
    /// Signed in: continue with the second factor as for any sign-in
    /// (`AccountStore::lock_first_factor` with `first_factor`), then set the session's cookies
    /// with `checked`.
    SignedIn {
        /// The provider's factor, for the account as read under its lock.
        first_factor: FirstFactor,
        /// Linked already, or created now.
        how: SignedInHow,
        /// Where the browser goes after.
        return_path: String,
        /// The proof [`BrowserSessions::issue`](crate::browser::BrowserSessions::issue) takes for
        /// this request, which the source check refuses (a browser sends the provider's redirect
        /// with `Sec-Fetch-Site: cross-site`): this browser started the sign-in and brought back its `state`, once
        /// ([`SourceChecked`]). Drop it when the sign-in waits for a second factor, whose own
        /// step checks its source.
        checked: SourceChecked,
    },
    /// An account has the address the provider vouches for: its owner signs in to link the
    /// identity (the link page, K8). Nothing is linked.
    SignInToLink {
        /// The pending flow.
        link: PendingLink,
        /// Where the browser goes after.
        return_path: String,
    },
    /// The address must be confirmed by mail first (the mail step, K8).
    VerificationRequired {
        /// The pending flow.
        link: PendingLink,
        /// Where the browser goes after.
        return_path: String,
    },
    /// Nobody signs in.
    Rejected(ExternalRejection),
}

/// Why a callback's transaction rolls back: a failure, or a sign-in that would continue past the
/// login flow's deadline ([`ExternalRejection::LoginExpired`]), whose pending flow the rollback
/// removes.
pub(super) enum Rollback<E> {
    Failed(ExternalFlowError<E>),
    LoginExpired,
}

impl<E> From<ExternalFlowError<E>> for Rollback<E> {
    fn from(error: ExternalFlowError<E>) -> Self {
        Self::Failed(error)
    }
}

impl<E> From<crate::external::store::ExternalAuthStoreError> for Rollback<E> {
    fn from(error: crate::external::store::ExternalAuthStoreError) -> Self {
        Self::Failed(ExternalFlowError::Store(error))
    }
}

impl<E> From<crate::accounts::AccountStoreError> for Rollback<E> {
    fn from(error: crate::accounts::AccountStoreError) -> Self {
        Self::Failed(ExternalFlowError::Accounts(error))
    }
}

impl<E> From<aster_forge_db::DbError> for Rollback<E> {
    fn from(error: aster_forge_db::DbError) -> Self {
        Self::Failed(ExternalFlowError::Database(error))
    }
}

impl<E> std::fmt::Display for Rollback<E> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Failed(_) => "the external callback failed",
            Self::LoginExpired => "the callback came after the login flow's deadline",
        })
    }
}

/// A callback's values, checked once.
pub(super) struct Claims<'p> {
    pub(super) namespace: IdentityNamespace,
    pub(super) subject: IdentitySubject,
    /// The reported address, when it is one.
    pub(super) email: Option<NormalizedEmail>,
    pub(super) profile: &'p ExternalAuthProfile,
}

impl Claims<'_> {
    pub(super) fn snapshot(&self) -> ProfileSnapshot<'_> {
        ProfileSnapshot {
            email: self.email.as_ref().map(NormalizedEmail::as_str),
            display_name: self.profile.display_name.as_deref(),
        }
    }
}

/// What the judgement under the provider's lock decided for a new identity.
pub(super) enum Judged {
    Answer(ExternalSignIn),
    /// Create the account, with this evidence.
    Create(Evidence),
}

impl<H: ExternalHooks> ExternalFlows<H> {
    /// Decides the callback `callback` with the driver's `profile`. The identity is looked up
    /// first, outside the transaction, and the account it names is locked first inside.
    ///
    /// - **Linked identity:** the account locked, the provider locked and re-read (off or the
    ///   address outside its domain list: rejected; no address: signed in, m9), the identity's
    ///   provider fence (another provider: rejected), its snapshots refreshed; an address the
    ///   provider is authoritative for in **this** sign-in's claims, equal to the account's under
    ///   the lock, is proven. Signed in, as [`SignedInHow::Linked`].
    /// - **New identity:** under the provider's lock, an address it doesn't vouch for (or none)
    ///   goes to the mail step, refused before a pending flow is stored when registration is
    ///   closed (`RegistrationClosed`) or the instance has no mail (`MailUnavailable`); one an
    ///   account has (any standing) asks its owner to sign in and link; a free one creates the
    ///   account when registration is open and creation immediate (proven if the provider is
    ///   authoritative for it, else assumed), and otherwise goes to the mail step under the same
    ///   checks. Creating locks the provider again and re-checks it. Of two first callbacks at
    ///   once, one creates the account and the other asks to sign in and link.
    ///
    /// The callback is the provider's redirect, which the source check refuses: a
    /// [`ExternalSignIn::SignedIn`] carries the proof the session's cookies take instead
    /// (`checked`), as `callback` was taken in the browser that started the sign-in.
    ///
    /// # Errors
    ///
    /// A store's or a hook's error, and an invalid identity in the profile.
    pub async fn finish_callback(
        &self,
        callback: LoginCallback,
        profile: &ExternalAuthProfile,
        context: &H::Context,
    ) -> Result<Answered<ExternalSignIn>, ExternalFlowError<H::Error>> {
        let answer = self.decide(&callback.flow, profile, context).await?;
        // Signed in, or refused: the sign-in ended, and its cookie with it. A pending flow (the
        // link page, the mail step) still checks it.
        let cookies = match answer {
            ExternalSignIn::SignedIn { .. } | ExternalSignIn::Rejected(_) => callback.clear,
            ExternalSignIn::SignInToLink { .. } | ExternalSignIn::VerificationRequired { .. } => {
                None
            }
        };
        Ok(Answered::new(answer, cookies.into_iter().collect()))
    }

    /// [`Self::finish_callback`]'s decision.
    async fn decide(
        &self,
        flow: &LoginFlow,
        profile: &ExternalAuthProfile,
        context: &H::Context,
    ) -> Result<ExternalSignIn, ExternalFlowError<H::Error>> {
        let claims = Claims {
            namespace: IdentityNamespace::new(profile.identity_namespace.clone())?,
            subject: IdentitySubject::new(profile.subject.clone())?,
            email: profile
                .email
                .as_deref()
                .and_then(|email| NormalizedEmail::parse(email).ok()),
            profile,
        };
        if let Some(identity) = self
            .stores
            .identities
            .find(&claims.namespace, &claims.subject)
            .await?
        {
            return self.linked(flow, &identity, &claims, context).await;
        }
        let hooks = self.accounts.hooks();
        let judged = with_transaction_retrying(
            &AuthConnection::new(self.accounts.db()),
            &self.retry,
            |Attempt { txn, .. }| Box::pin(self.judge_in(txn, flow, &claims)),
            |rollback: &Rollback<H::Error>| match rollback {
                Rollback::Failed(error) => error.is_retryable(|hook| hooks.is_retryable(hook)),
                Rollback::LoginExpired => false,
            },
        )
        .await;
        match judged {
            Ok(Judged::Answer(answer)) => Ok(answer),
            Ok(Judged::Create(evidence)) => self.create(flow, &claims, evidence, context).await,
            Err(Rollback::LoginExpired) => {
                Ok(ExternalSignIn::Rejected(ExternalRejection::LoginExpired))
            }
            Err(Rollback::Failed(error)) => Err(error),
        }
    }

    /// A linked identity's sign-in, in a transaction of its own.
    pub(super) async fn linked(
        &self,
        flow: &LoginFlow,
        identity: &ExternalIdentity,
        claims: &Claims<'_>,
        context: &H::Context,
    ) -> Result<ExternalSignIn, ExternalFlowError<H::Error>> {
        let hooks = self.accounts.hooks();
        with_transaction_retrying(
            &AuthConnection::new(self.accounts.db()),
            &self.retry,
            |Attempt { txn, .. }| Box::pin(self.linked_in(txn, flow, identity, claims, context)),
            |error: &ExternalFlowError<H::Error>| {
                error.is_retryable(|hook| hooks.is_retryable(hook))
            },
        )
        .await
    }

    /// The linked identity's transaction.
    async fn linked_in(
        &self,
        auth: AuthTxn<'_, Open, NoAccount>,
        flow: &LoginFlow,
        identity: &ExternalIdentity,
        claims: &Claims<'_>,
        context: &H::Context,
    ) -> Result<ExternalSignIn, ExternalFlowError<H::Error>> {
        let AccountLock::Held(held) = self
            .accounts
            .account_store()
            .lock(auth, identity.account)
            .await?
        else {
            return Ok(ExternalSignIn::Rejected(
                ExternalRejection::AccountUnavailable,
            ));
        };
        // The account lifecycle's sign-in rule (`Event::SignIn`): an account that may not sign in
        // is unavailable. A due access review is the session lock's answer, after this step
        // (`AccountStore::lock_first_factor`), as for every first factor.
        let state = Live::of(held.account(), held.locked_at());
        if sign_in_refusal(state, SessionOrigin::SignIn)? == Some(Reason::MayNotSignIn) {
            return Ok(ExternalSignIn::Rejected(
                ExternalRejection::AccountUnavailable,
            ));
        }
        let held = held.advance::<Provider>();
        let Some(policy) = self.policy_in(held.auth(), flow).await? else {
            return Ok(ExternalSignIn::Rejected(
                ExternalRejection::ProviderUnavailable,
            ));
        };
        if claims
            .email
            .as_ref()
            .is_some_and(|email| !policy.admits(email))
        {
            return Ok(ExternalSignIn::Rejected(
                ExternalRejection::DomainNotAllowed,
            ));
        }
        let mut held = held.advance::<Identity>();
        match self
            .stores
            .identities
            .sign_in_in(held.auth(), identity, flow.provider(), claims.snapshot())
            .await?
        {
            SignIn::Recorded(_) => {}
            SignIn::ProviderMismatch => {
                return Ok(ExternalSignIn::Rejected(
                    ExternalRejection::LinkedThroughAnotherProvider,
                ));
            }
            SignIn::NotLinked => {
                return Ok(ExternalSignIn::Rejected(
                    ExternalRejection::AccountUnavailable,
                ));
            }
        }
        // The silent proof: this sign-in's claims, the address under the lock.
        if let Some(email) = &claims.email
            && email.as_str() == held.account().email()
            && policy.evidence(claims.profile, email) == Evidence::Authoritative
        {
            self.accounts
                .prove_through_provider_in(&mut held, context)
                .await?;
        }
        Ok(signed_in(
            flow,
            FirstFactor::established(held.account()),
            SignedInHow::Linked,
        ))
    }

    /// A new identity, judged under the provider's lock: the address ([`vouched`]), then whether
    /// an account has it (read after the lock), then whether the provider creates the account.
    async fn judge_in(
        &self,
        auth: AuthTxn<'_, Open, NoAccount>,
        flow: &LoginFlow,
        claims: &Claims<'_>,
    ) -> Result<Judged, Rollback<H::Error>> {
        let auth = auth.advance::<Provider>();
        let Some(policy) = self.policy_in(&auth, flow).await? else {
            return Ok(Judged::Answer(ExternalSignIn::Rejected(
                ExternalRejection::ProviderUnavailable,
            )));
        };
        let (email, evidence) = match vouched(&policy, claims) {
            Ok(vouched) => vouched,
            Err(verdict) => {
                return self
                    .answer_in(&auth, &policy, flow, claims, verdict)
                    .await
                    .map(Judged::Answer);
            }
        };
        // After the provider's lock: an account with the address asks its owner to sign in and
        // link.
        if self
            .accounts
            .account_store()
            .find_by_email_in(&auth.transaction(), email)
            .await?
            .is_some()
        {
            return self
                .answer_in(
                    &auth,
                    &policy,
                    flow,
                    claims,
                    Verdict::Pending(Pending::Link, evidence),
                )
                .await
                .map(Judged::Answer);
        }
        if !policy.registration_open {
            return Ok(Judged::Answer(ExternalSignIn::Rejected(
                ExternalRejection::RegistrationClosed,
            )));
        }
        match policy.account_creation {
            AccountCreation::Immediate => Ok(Judged::Create(evidence)),
            AccountCreation::AfterMailConfirmation => self
                .answer_in(
                    &auth,
                    &policy,
                    flow,
                    claims,
                    Verdict::Pending(Pending::Verify, evidence),
                )
                .await
                .map(Judged::Answer),
        }
    }

    /// The answer of `verdict`: a refusal, or the pending flow it leaves. The mail step exists
    /// only while registration is open and mail is available: a `Pending::Verify` without either
    /// is refused here, before its pending flow is stored.
    pub(super) async fn answer_in<S: Holder>(
        &self,
        auth: &AuthTxn<'_, Provider, S>,
        policy: &ProviderPolicy,
        flow: &LoginFlow,
        claims: &Claims<'_>,
        verdict: Verdict,
    ) -> Result<ExternalSignIn, Rollback<H::Error>> {
        match verdict {
            Verdict::Refused(rejection) => Ok(ExternalSignIn::Rejected(rejection)),
            Verdict::Pending(Pending::Verify, _) if !policy.registration_open => Ok(
                ExternalSignIn::Rejected(ExternalRejection::RegistrationClosed),
            ),
            Verdict::Pending(Pending::Verify, _)
                if policy.mail == MailAvailability::Unavailable =>
            {
                Ok(ExternalSignIn::Rejected(ExternalRejection::MailUnavailable))
            }
            Verdict::Pending(pending, evidence) => {
                self.pending_in(auth, flow, claims, pending, evidence).await
            }
        }
    }

    /// The provider of `flow`, locked shared and read again; `None` when it is gone or off.
    pub(super) async fn policy_in<S: Holder>(
        &self,
        auth: &AuthTxn<'_, Provider, S>,
        flow: &LoginFlow,
    ) -> Result<Option<ProviderPolicy>, ExternalFlowError<H::Error>> {
        let policy = self
            .accounts
            .hooks()
            .lock_provider_in(auth.transaction(), flow.provider())
            .await
            .map_err(ExternalFlowError::Hook)?;
        Ok(policy.filter(|policy| policy.enabled))
    }

    /// Writes the pending flow of `claims` for `pending`, from the consumed login flow: the
    /// address only when the provider vouches for it (`evidence`, judged under its lock), never
    /// from the raw verified flag. The insert is the transaction's last write, after the
    /// provider's lock; the other lockers of the pending-flow rows and ranges (the expiry sweep,
    /// committing per statement, and the mail step under the provider's shared lock) never wait
    /// on the provider, a username claim or an account, so no cycle forms (K8 keeps it so).
    async fn pending_in<S: Holder>(
        &self,
        auth: &AuthTxn<'_, Provider, S>,
        flow: &LoginFlow,
        claims: &Claims<'_>,
        pending: Pending,
        evidence: Evidence,
    ) -> Result<ExternalSignIn, Rollback<H::Error>> {
        let token = random_token();
        let identity = PendingIdentity {
            namespace: &claims.namespace,
            subject: &claims.subject,
            provider_email: claims
                .email
                .as_ref()
                .filter(|_| evidence != Evidence::None)
                .map(NormalizedEmail::as_str),
            display_name: claims.profile.display_name.as_deref(),
            preferred_username: claims.profile.preferred_username.as_deref(),
        };
        let inserted = self
            .stores
            .flows
            .insert_pending_in(
                auth,
                flow,
                &FlowHash::of(&token),
                identity,
                FlowLifetime::from_secs(PENDING_FLOW_SECS)?,
            )
            .await?;
        // Its creation time is the store's clock read after the insert took its lock (D1). From
        // a callback decided after the login flow's deadline, the pending flow could outlive the
        // browser's cookie: refused, and the rollback removes it.
        if inserted.created_at >= flow.expires_at() {
            log_late(flow);
            return Err(Rollback::LoginExpired);
        }
        let (link, return_path) = (PendingLink(token), flow.return_path().to_owned());
        Ok(match pending {
            Pending::Link => ExternalSignIn::SignInToLink { link, return_path },
            Pending::Verify => ExternalSignIn::VerificationRequired { link, return_path },
        })
    }
}

/// The answer that signs the account of `first_factor` in through `flow`, the login flow
/// [`ExternalFlows::begin_callback`] consumed in the browser that started it: the one place a
/// callback makes a [`SourceChecked`]. Only the transaction that signs the account in answers it,
/// and only once it committed; every refusal, pending flow and error answers without one.
pub(super) fn signed_in(
    flow: &LoginFlow,
    first_factor: FirstFactor,
    how: SignedInHow,
) -> ExternalSignIn {
    ExternalSignIn::SignedIn {
        first_factor,
        how,
        return_path: flow.return_path().to_owned(),
        checked: SourceChecked::of_external_callback(),
    }
}

/// Logs a callback refused for coming after its login flow's deadline, at DEBUG (#294): returned
/// as a rejection, as the other callback rejections are, which the product renders and audits as
/// it chooses. The provider only.
fn log_late(flow: &LoginFlow) {
    aster_forge_logging::debug!(
        provider_id = flow.provider().get(),
        outcome = "login_expired",
        "external callback refused"
    );
}

/// Which pending flow a callback leaves.
#[derive(Clone, Copy)]
pub(super) enum Pending {
    /// The owner of the address signs in and links.
    Link,
    /// The address is confirmed by mail.
    Verify,
}

/// A new identity's answer that creates nothing.
pub(super) enum Verdict {
    /// Refused.
    Refused(ExternalRejection),
    /// A pending flow, with what the provider's claims vouch for its address.
    Pending(Pending, Evidence),
}

/// The address a new identity reports, judged under the provider's lock: no address, or one the
/// provider doesn't vouch for, goes to the mail step; one outside the domain list is refused.
/// `Ok`: the address and how much the provider vouches for it. The judgement and the creation
/// that finds the address taken (`create_in`) both decide with it; a taken address then asks its
/// owner to sign in and link.
pub(super) fn vouched<'c>(
    policy: &ProviderPolicy,
    claims: &'c Claims<'_>,
) -> Result<(&'c NormalizedEmail, Evidence), Verdict> {
    let Some(email) = &claims.email else {
        return Err(Verdict::Pending(Pending::Verify, Evidence::None));
    };
    if !policy.admits(email) {
        return Err(Verdict::Refused(ExternalRejection::DomainNotAllowed));
    }
    match policy.evidence(claims.profile, email) {
        Evidence::None => Err(Verdict::Pending(Pending::Verify, Evidence::None)),
        evidence @ (Evidence::Authoritative | Evidence::Verified) => Ok((email, evidence)),
    }
}
