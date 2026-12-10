//! Deciding a callback with the profile the driver returned: [`ExternalFlows::finish_callback`].

use aster_forge_auth::accounts::{Account, AccountLock, AccountStatus, EmailStanding};
use aster_forge_auth::sign_in::FirstFactor;
use aster_forge_auth::stage::{Holder, Identity, NoAccount, Open, Provider};
use aster_forge_auth::{AuthConnection, AuthTxn};
use aster_forge_db::transaction::{Attempt, with_transaction_retry};
use aster_forge_validation::email::NormalizedEmail;

use super::policy::{AccountCreation, Evidence, ProviderLock, ProviderPolicy};
use super::start::{LoginCallback, random_token};
use super::{ExternalFlowError, ExternalFlows, ExternalHooks};
use crate::flow::ExternalAuthProfile;
use crate::store::flows::{FlowHash, FlowLifetime, LoginFlow, PendingIdentity};
use crate::store::identities::link::{ProfileSnapshot, SignIn};
use crate::store::{ExternalIdentity, IdentityNamespace, IdentitySubject};

/// How long a pending flow (linking, the mail step) waits: 15 minutes.
const PENDING_FLOW_SECS: u32 = 900;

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
    /// The identity claimed an account prepared in advance (design §2.7).
    Claimed,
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
    /// The address belongs to an account an administrator prepared: "ask your administrator"
    /// (claimed in K9).
    AskYourAdministrator,
    /// The instance takes no new accounts.
    RegistrationClosed,
    /// No free username came of the provider's claims: "try again".
    TryAgain,
    /// The provider changed between the decision and its lock: "start again".
    ProviderChanged,
}

/// What [`ExternalFlows::finish_callback`] decided.
#[derive(Debug)]
#[must_use]
pub enum ExternalSignIn {
    /// Signed in: continue with the second factor as for any sign-in
    /// (`AccountStore::lock_first_factor` with `first_factor`).
    SignedIn {
        /// The provider's factor, for the account as read under its lock.
        first_factor: FirstFactor,
        /// Linked already, or created now.
        how: SignedInHow,
        /// Where the browser goes after.
        return_path: String,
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
    /// Claim the prepared account `account` by `kind`, with this evidence for the reported
    /// address (K9).
    Claim {
        account: aster_forge_auth::AccountId,
        kind: aster_forge_auth::flows::ClaimKind,
        evidence: Evidence,
    },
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
    ///   goes to the mail step; one an account has (any standing) asks its owner to sign in and
    ///   link (one awaiting a claim: "ask your administrator"); a free one creates the account
    ///   when registration is open and creation immediate (proven if the provider is
    ///   authoritative for it, else assumed), else goes to the mail step. Creating locks the
    ///   provider again and re-checks it. Of two first callbacks at once, one creates the account
    ///   and the other asks to sign in and link.
    ///
    /// # Errors
    ///
    /// A store's or a hook's error, and an invalid identity in the profile.
    pub async fn finish_callback(
        &self,
        callback: LoginCallback,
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
        let flow = &callback.flow;
        if let Some(identity) = self
            .stores
            .identities
            .find(&claims.namespace, &claims.subject)
            .await?
        {
            return self.linked(flow, &identity, &claims, context).await;
        }
        let owner = match &claims.email {
            Some(email) => {
                self.stores
                    .accounts
                    .find_by_email_in(&self.stores.db, email)
                    .await?
            }
            None => None,
        };
        let hooks = &self.hooks;
        let judged = with_transaction_retry(
            &AuthConnection::new(&self.stores.db),
            &self.retry,
            |Attempt { txn, .. }| Box::pin(self.judge_in(txn, flow, &claims, owner.as_ref())),
            |error: &ExternalFlowError<H::Error>| {
                error.is_retryable(|hook| hooks.is_retryable(hook))
            },
        )
        .await?;
        match judged {
            Judged::Answer(answer) => Ok(answer),
            Judged::Create(evidence) => self.create(flow, &claims, evidence, context).await,
            Judged::Claim {
                account,
                kind,
                evidence,
            } => {
                self.claim(flow, &claims, account, kind, evidence, context)
                    .await
            }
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
        let hooks = &self.hooks;
        with_transaction_retry(
            &AuthConnection::new(&self.stores.db),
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
        let AccountLock::Held(held) = self.stores.accounts.lock(auth, identity.account).await?
        else {
            return Ok(ExternalSignIn::Rejected(
                ExternalRejection::AccountUnavailable,
            ));
        };
        if !may_sign_in(held.account()) {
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
        Ok(ExternalSignIn::SignedIn {
            first_factor: FirstFactor::provider(held.account()),
            how: SignedInHow::Linked,
            return_path: flow.return_path().to_owned(),
        })
    }

    /// A new identity, judged under the provider's lock (`owner`: the live account with the
    /// reported address, looked up before the transaction).
    async fn judge_in(
        &self,
        auth: AuthTxn<'_, Open, NoAccount>,
        flow: &LoginFlow,
        claims: &Claims<'_>,
        owner: Option<&Account>,
    ) -> Result<Judged, ExternalFlowError<H::Error>> {
        let auth = auth.advance::<Provider>();
        let Some(policy) = self.policy_in(&auth, flow).await? else {
            return Ok(Judged::Answer(ExternalSignIn::Rejected(
                ExternalRejection::ProviderUnavailable,
            )));
        };
        // The domain list first: an address outside it is refused, a claim included.
        if claims
            .email
            .as_ref()
            .is_some_and(|email| !policy.admits(email))
        {
            return Ok(Judged::Answer(ExternalSignIn::Rejected(
                ExternalRejection::DomainNotAllowed,
            )));
        }
        if let Some(claim) = self.claim_by_id_in(&auth, &policy, claims).await? {
            return Ok(claim);
        }
        let Some(email) = &claims.email else {
            return self
                .pending_in(&auth, flow, claims, Pending::Verify)
                .await
                .map(Judged::Answer);
        };
        let evidence = policy.evidence(claims.profile, email);
        if evidence == Evidence::None {
            return self
                .pending_in(&auth, flow, claims, Pending::Verify)
                .await
                .map(Judged::Answer);
        }
        if let Some(owner) = owner {
            if matches!(owner.standing(), EmailStanding::AwaitingClaim) {
                return Ok(
                    match self
                        .claim_by_email_in(&auth, flow, claims, owner, evidence)
                        .await?
                    {
                        Some(claim) => claim,
                        None => Judged::Answer(ExternalSignIn::Rejected(
                            ExternalRejection::AskYourAdministrator,
                        )),
                    },
                );
            }
            return self
                .pending_in(&auth, flow, claims, Pending::Link)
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
                .pending_in(&auth, flow, claims, Pending::Verify)
                .await
                .map(Judged::Answer),
        }
    }

    /// The provider of `flow`, locked shared and read again; `None` when it is gone or off.
    pub(super) async fn policy_in<S: Holder>(
        &self,
        auth: &AuthTxn<'_, Provider, S>,
        flow: &LoginFlow,
    ) -> Result<Option<ProviderPolicy>, ExternalFlowError<H::Error>> {
        let policy = self
            .hooks
            .lock_provider_in(auth, flow.provider(), ProviderLock::Shared)
            .await
            .map_err(ExternalFlowError::Hook)?;
        Ok(policy.filter(|policy| policy.enabled))
    }

    /// Writes the pending flow of `claims` for `pending` (a fresh 256-bit key nobody else locks,
    /// so after the provider's lock), from the consumed login flow.
    pub(super) async fn pending_in<S: Holder>(
        &self,
        auth: &AuthTxn<'_, Provider, S>,
        flow: &LoginFlow,
        claims: &Claims<'_>,
        pending: Pending,
    ) -> Result<ExternalSignIn, ExternalFlowError<H::Error>> {
        let token = random_token();
        let identity = PendingIdentity {
            namespace: &claims.namespace,
            subject: &claims.subject,
            provider_email: claims
                .email
                .as_ref()
                .filter(|_| claims.profile.email_verified)
                .map(NormalizedEmail::as_str),
            display_name: claims.profile.display_name.as_deref(),
            preferred_username: claims.profile.preferred_username.as_deref(),
            claim_id: claims.profile.claim_id(),
        };
        self.stores
            .flows
            .insert_pending_in(
                auth,
                flow,
                &FlowHash::of(&token),
                identity,
                FlowLifetime::from_secs(PENDING_FLOW_SECS)?,
            )
            .await?;
        let (link, return_path) = (PendingLink(token), flow.return_path().to_owned());
        Ok(match pending {
            Pending::Link => ExternalSignIn::SignInToLink { link, return_path },
            Pending::Verify => ExternalSignIn::VerificationRequired { link, return_path },
        })
    }
}

/// Which pending flow a callback leaves.
#[derive(Clone, Copy)]
pub(super) enum Pending {
    /// The owner of the address signs in and links.
    Link,
    /// The address is confirmed by mail.
    Verify,
}

/// Whether a linked account may sign in through its provider: active, and not awaiting
/// activation or a claim.
fn may_sign_in(account: &Account) -> bool {
    account.status() == AccountStatus::Active
        && !matches!(
            account.standing(),
            EmailStanding::AwaitingActivation | EmailStanding::AwaitingClaim
        )
}
