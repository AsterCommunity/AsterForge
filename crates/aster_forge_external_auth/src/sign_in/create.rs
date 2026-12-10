//! Creating the account of a new identity: [`ExternalFlows::create`], with a username from the
//! provider's claims.

use aster_forge_auth::flows::{ProviderAccount, ProviderCreated, ProviderEvidence};
use aster_forge_auth::sign_in::FirstFactor;
use aster_forge_auth::stage::{Identity, NoAccount, Open, Provider};
use aster_forge_auth::{AuthConnection, AuthTxn};
use aster_forge_db::transaction::{Attempt, with_transaction_retry};
use aster_forge_validation::identity::username::Username;
use rand::RngExt as _;

use super::callback::{Claims, ExternalRejection, ExternalSignIn, SignedInHow, owned, vouched};
use super::policy::{AccountCreation, Evidence};
use super::{ExternalFlowError, ExternalFlows, ExternalHooks};
use crate::store::flows::LoginFlow;
use crate::store::identities::link::{LinkOutcome, NewIdentity};

/// How many usernames a creation tries: the claims' own, then four with a random suffix.
const USERNAME_TRIES: usize = 5;

/// Why a creation's transaction rolls back.
pub(super) enum Abort<E> {
    Failed(ExternalFlowError<E>),
    /// The provider no longer allows the creation under its lock.
    ProviderChanged,
    /// Another callback linked the identity meanwhile.
    IdentityTaken,
    /// An administrator prepared an account for the identity's claim id meanwhile (O69): the
    /// next sign-in claims that account, never a new one.
    Prepared,
}

impl<E> From<ExternalFlowError<E>> for Abort<E> {
    fn from(error: ExternalFlowError<E>) -> Self {
        Self::Failed(error)
    }
}

impl<E> From<aster_forge_auth::flows::FlowError<E>> for Abort<E> {
    fn from(error: aster_forge_auth::flows::FlowError<E>) -> Self {
        Self::Failed(ExternalFlowError::Flow(error))
    }
}

impl<E> From<crate::store::ExternalAuthStoreError> for Abort<E> {
    fn from(error: crate::store::ExternalAuthStoreError) -> Self {
        Self::Failed(ExternalFlowError::Store(error))
    }
}

impl<E> std::fmt::Display for Abort<E> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Failed(_) => "the external account creation failed",
            Self::ProviderChanged => "the provider changed during the sign-in",
            Self::IdentityTaken => "the identity was linked meanwhile",
            Self::Prepared => "an account was prepared for the identity meanwhile",
        })
    }
}

impl<E> From<aster_forge_db::DbError> for Abort<E> {
    fn from(error: aster_forge_db::DbError) -> Self {
        Self::Failed(ExternalFlowError::Database(error))
    }
}

impl<H: ExternalHooks> ExternalFlows<H> {
    /// Creates the account of `claims`' new identity, which the judgement under the provider's
    /// lock allowed with `evidence`, in a transaction of its own: the account (a username from
    /// the claims, up to five tries), the provider locked again and re-checked, the identity
    /// linked. An address taken meanwhile is judged again with its owner, as the judgement
    /// judges it; an identity linked meanwhile signs in through it.
    pub(super) async fn create(
        &self,
        flow: &LoginFlow,
        claims: &Claims<'_>,
        evidence: Evidence,
        context: &H::Context,
    ) -> Result<ExternalSignIn, ExternalFlowError<H::Error>> {
        // Between the judgement and the creation (two transactions): a preparation committed
        // here is read again under the provider's lock.
        aster_forge_db::pause_point!("external_auth.create.judged");
        let hooks = &self.hooks;
        let created = with_transaction_retry(
            &AuthConnection::new(&self.stores.db),
            &self.retry,
            |Attempt { txn, .. }| Box::pin(self.create_in(txn, flow, claims, evidence, context)),
            |abort: &Abort<H::Error>| match abort {
                Abort::Failed(error) => error.is_retryable(|hook| hooks.is_retryable(hook)),
                Abort::ProviderChanged | Abort::IdentityTaken | Abort::Prepared => false,
            },
        )
        .await;
        match created {
            Ok(answer) => Ok(answer),
            Err(Abort::ProviderChanged) => {
                Ok(ExternalSignIn::Rejected(ExternalRejection::ProviderChanged))
            }
            // A sign-in now claims that account: sign in again.
            Err(Abort::Prepared) => Ok(ExternalSignIn::Rejected(ExternalRejection::TryAgain)),
            Err(Abort::IdentityTaken) => {
                // Another callback created the account and linked the identity: sign in through it.
                match self
                    .stores
                    .identities
                    .find(&claims.namespace, &claims.subject)
                    .await?
                {
                    Some(identity) => self.linked(flow, &identity, claims, context).await,
                    None => Ok(ExternalSignIn::Rejected(ExternalRejection::TryAgain)),
                }
            }
            Err(Abort::Failed(error)) => Err(error),
        }
    }

    /// The creation's transaction.
    async fn create_in(
        &self,
        auth: AuthTxn<'_, Open, NoAccount>,
        flow: &LoginFlow,
        claims: &Claims<'_>,
        evidence: Evidence,
        context: &H::Context,
    ) -> Result<ExternalSignIn, Abort<H::Error>> {
        let (Some(email), Some(evidence)) = (&claims.email, provider_evidence(evidence)) else {
            return Err(Abort::ProviderChanged);
        };
        let mut auth = auth;
        let mut names = usernames(&self.usernames, claim_hints(claims));
        let held = loop {
            let Some(username) = names.next() else {
                return Ok(ExternalSignIn::Rejected(ExternalRejection::TryAgain));
            };
            let new = ProviderAccount {
                username: &username,
                email,
                evidence,
                display_name: claims.profile.display_name.as_deref(),
            };
            match self
                .accounts
                .create_from_provider_in(auth, new, context)
                .await?
            {
                ProviderCreated::Held(held) => break held,
                ProviderCreated::UsernameTaken(back) => auth = back,
                ProviderCreated::EmailTaken { auth: back, owner } => {
                    // Another first callback (or an administrator) took the address since the
                    // judgement: judged again, as the judgement does, with the owner read under
                    // its shared lock.
                    let back = back.advance::<Provider>();
                    let Some(policy) = self.policy_in(&back, flow).await? else {
                        return Err(Abort::ProviderChanged);
                    };
                    let verdict = match vouched(&policy, claims) {
                        Ok((_, evidence)) => owned(&owner, evidence),
                        Err(verdict) => verdict,
                    };
                    return Ok(self.answer_in(&back, flow, claims, verdict).await?);
                }
            }
        };
        let held = held.advance::<Provider>();
        let still = self.policy_in(held.auth(), flow).await?.filter(|policy| {
            policy.registration_open
                && policy.account_creation == AccountCreation::Immediate
                && policy.admits(email)
                && policy.evidence(claims.profile, email) == evidence_of(evidence)
        });
        if still.is_none() {
            return Err(Abort::ProviderChanged);
        }
        // O69: the preparation's exclusive lock orders it before this shared one, and the
        // judgement was another transaction; read the preparations again.
        if let Some(id) = claims.profile.claim_id()
            && self
                .stores
                .identities
                .prepared_for(&held.auth().transaction(), id)
                .await?
                .is_some()
        {
            return Err(Abort::Prepared);
        }
        let held = held.advance::<Identity>();
        let new = NewIdentity {
            provider: flow.provider(),
            namespace: &claims.namespace,
            subject: &claims.subject,
            profile: claims.snapshot(),
        };
        match self.stores.identities.link_in(held.auth(), new).await? {
            LinkOutcome::Linked(_) => {}
            LinkOutcome::IdentityTaken
            | LinkOutcome::AlreadyThisAccount(_)
            | LinkOutcome::ProviderSlotTaken => return Err(Abort::IdentityTaken),
        }
        Ok(ExternalSignIn::SignedIn {
            first_factor: FirstFactor::provider(held.account()),
            how: SignedInHow::Created,
            return_path: flow.return_path().to_owned(),
        })
    }
}

/// The evidence an account is created with: authoritative or verified, never none.
const fn provider_evidence(evidence: Evidence) -> Option<ProviderEvidence> {
    match evidence {
        Evidence::Authoritative => Some(ProviderEvidence::Authoritative),
        Evidence::Verified => Some(ProviderEvidence::Verified),
        Evidence::None => None,
    }
}

const fn evidence_of(evidence: ProviderEvidence) -> Evidence {
    match evidence {
        ProviderEvidence::Authoritative => Evidence::Authoritative,
        ProviderEvidence::Verified => Evidence::Verified,
    }
}

/// The usernames a creation tries: one from the first of `hints` the policy can derive one from
/// (the claims' preferred username, display name, the address's local part), else "user", then
/// that one with a random four-digit suffix.
pub(super) fn usernames(
    policy: &aster_forge_validation::identity::username::UsernamePolicy,
    hints: impl IntoIterator<Item = Option<String>>,
) -> impl Iterator<Item = Username> + '_ {
    let base = hints
        .into_iter()
        .flatten()
        .chain(Some("user".to_owned()))
        .find_map(|hint| policy.derive(&hint));
    let first = base.clone();
    let suffixed = (1..USERNAME_TRIES).filter_map(move |_| {
        let suffix = format!("{:04}", rand::rng().random_range(0..10_000_u32));
        base.as_ref()
            .and_then(|base| policy.with_suffix(base, &suffix))
    });
    first.into_iter().chain(suffixed)
}

/// The username hints of a callback's claims.
fn claim_hints(claims: &Claims<'_>) -> [Option<String>; 3] {
    [
        claims.profile.preferred_username.clone(),
        claims.profile.display_name.clone(),
        claims.email.as_ref().and_then(|email| {
            email
                .as_str()
                .split_once('@')
                .map(|(local, _)| local.to_owned())
        }),
    ]
}
