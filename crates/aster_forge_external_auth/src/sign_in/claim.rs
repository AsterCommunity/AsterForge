//! The claim of an account prepared in advance (K9, design §2.7): judged in the callback under
//! the provider's lock, then claimed in a transaction of its own, the provider locked again.

use aster_forge_auth::accounts::{Account, AccountLock, AccountStatus};
use aster_forge_auth::flows::ClaimKind;
use aster_forge_auth::sign_in::FirstFactor;
use aster_forge_auth::stage::{Flow, Holder, Identity, NoAccount, Open, Provider};
use aster_forge_auth::{AccountId, AuthConnection, AuthTxn};
use aster_forge_db::transaction::{Attempt, with_transaction_retry};

use super::callback::{Claims, ExternalRejection, ExternalSignIn, Judged, SignedInHow};
use super::create::Abort;
use super::policy::{Evidence, ProviderPolicy};
use super::{ExternalFlowError, ExternalFlows, ExternalHooks};
use crate::store::flows::LoginFlow;
use crate::store::identities::link::{LinkOutcome, NewIdentity};
use crate::store::prepared::PreparedMethod;

impl<H: ExternalHooks> ExternalFlows<H> {
    /// A new identity whose claim id an account is prepared for: that claim, judged under the
    /// provider's lock (the address plays no part). `None`: nothing is prepared for it.
    pub(super) async fn claim_by_id_in<S: Holder>(
        &self,
        auth: &AuthTxn<'_, Provider, S>,
        policy: &ProviderPolicy,
        claims: &Claims<'_>,
    ) -> Result<Option<Judged>, ExternalFlowError<H::Error>> {
        let Some(id) = claims.profile.claim_id() else {
            return Ok(None);
        };
        let Some(account) = self
            .stores
            .identities
            .prepared_for(&auth.transaction(), id)
            .await?
        else {
            return Ok(None);
        };
        let evidence = claims.email.as_ref().map_or(Evidence::None, |email| {
            policy.evidence(claims.profile, email)
        });
        Ok(Some(Judged::Claim {
            account,
            kind: ClaimKind::ExternalId,
            evidence,
        }))
    }

    /// The account `owner` awaits a claim and this sign-in is authoritative for its address:
    /// its claim, when it is prepared for this provider and its issuer. `None`: "ask your
    /// administrator".
    pub(super) async fn claim_by_email_in<S: Holder>(
        &self,
        auth: &AuthTxn<'_, Provider, S>,
        flow: &LoginFlow,
        claims: &Claims<'_>,
        owner: &Account,
        evidence: Evidence,
    ) -> Result<Option<Judged>, ExternalFlowError<H::Error>> {
        if evidence != Evidence::Authoritative {
            return Ok(None);
        }
        let prepared = self
            .stores
            .identities
            .prepared_of(&auth.transaction(), owner.id())
            .await?;
        Ok(
            prepared_by_email(prepared.as_ref(), flow, claims).then_some(Judged::Claim {
                account: owner.id(),
                kind: ClaimKind::AuthoritativeEmail,
                evidence,
            }),
        )
    }

    /// Claims `account` for `claims`' new identity, in a transaction of its own; the answers as
    /// for a creation.
    pub(super) async fn claim(
        &self,
        flow: &LoginFlow,
        claims: &Claims<'_>,
        account: AccountId,
        kind: ClaimKind,
        evidence: Evidence,
        context: &H::Context,
    ) -> Result<ExternalSignIn, ExternalFlowError<H::Error>> {
        // Between the judgement and the claim: the claim locks the account and reads its
        // preparation again, so a preparation changed or removed meanwhile claims nothing.
        aster_forge_db::pause_point!("external_auth.claim.judged");
        let hooks = &self.hooks;
        let claimed = with_transaction_retry(
            &AuthConnection::new(&self.stores.db),
            &self.retry,
            |Attempt { txn, .. }| {
                Box::pin(self.claim_in(txn, flow, claims, (account, kind, evidence), context))
            },
            |abort: &Abort<H::Error>| match abort {
                Abort::Failed(error) => error.is_retryable(|hook| hooks.is_retryable(hook)),
                Abort::ProviderChanged | Abort::IdentityTaken | Abort::Prepared => false,
            },
        )
        .await;
        match claimed {
            Ok(answer) => {
                if matches!(answer, ExternalSignIn::SignedIn { .. }) {
                    self.stores.mail_wakeup.notify();
                }
                Ok(answer)
            }
            Err(Abort::ProviderChanged) => {
                Ok(ExternalSignIn::Rejected(ExternalRejection::ProviderChanged))
            }
            Err(Abort::IdentityTaken | Abort::Prepared) => {
                Ok(ExternalSignIn::Rejected(ExternalRejection::TryAgain))
            }
            Err(Abort::Failed(error)) => Err(error),
        }
    }

    /// The claim's transaction: the account locked (live, active, still prepared as judged), the
    /// claim written (the product admits it), the prepared sign-in removed, the provider locked
    /// again and re-checked (changed: rolled back), the identity linked, the notice and audit.
    async fn claim_in(
        &self,
        auth: AuthTxn<'_, Open, NoAccount>,
        flow: &LoginFlow,
        claims: &Claims<'_>,
        (account, kind, evidence): (AccountId, ClaimKind, Evidence),
        context: &H::Context,
    ) -> Result<ExternalSignIn, Abort<H::Error>> {
        let AccountLock::Held(held) = self
            .stores
            .accounts
            .lock(auth, account)
            .await
            .map_err(ExternalFlowError::Accounts)?
        else {
            return Ok(rejected(ExternalRejection::AccountUnavailable));
        };
        if held.account().status() != AccountStatus::Active {
            return Ok(rejected(ExternalRejection::AccountUnavailable));
        }
        let prepared = self
            .stores
            .identities
            .prepared_of(&held.auth().transaction(), account)
            .await?;
        let still = match kind {
            ClaimKind::ExternalId => matches!(
                &prepared,
                Some(PreparedMethod::ExternalId(id)) if claims.profile.claim_id() == Some(id)
            ),
            ClaimKind::AuthoritativeEmail => prepared_by_email(prepared.as_ref(), flow, claims),
        };
        if !still {
            return Ok(rejected(ExternalRejection::AskYourAdministrator));
        }
        let address = claims
            .email
            .as_ref()
            .filter(|email| email.as_str() == held.account().email());
        // By authority, only the address it vouches for, as the account has it now (an
        // administrator may have changed it since the judgement).
        if kind == ClaimKind::AuthoritativeEmail && address.is_none() {
            return Ok(rejected(ExternalRejection::AskYourAdministrator));
        }
        let proven = address.is_some()
            && (kind == ClaimKind::AuthoritativeEmail || evidence == Evidence::Authoritative);
        let Some(held) = self.accounts.claim_in(held, kind, proven).await? else {
            return Ok(rejected(ExternalRejection::AskYourAdministrator));
        };
        let held = held.advance::<Flow>();
        self.stores
            .identities
            .unprepare_in(held.auth())
            .await
            .map_err(ExternalFlowError::Database)?;
        let held = held.advance::<Provider>();
        let policy = self.policy_in(held.auth(), flow).await?;
        if !policy
            .as_ref()
            .is_some_and(|policy| still_claims(policy, claims, evidence))
        {
            return Err(Abort::ProviderChanged);
        }
        let held = held.advance::<Identity>();
        let new = NewIdentity {
            provider: flow.provider(),
            namespace: &claims.namespace,
            subject: &claims.subject,
            profile: claims.snapshot(),
        };
        if !matches!(
            self.stores.identities.link_in(held.auth(), new).await?,
            LinkOutcome::Linked(_)
        ) {
            return Err(Abort::IdentityTaken);
        }
        let name = policy
            .as_ref()
            .map_or("", |policy| policy.display_name.as_str());
        let external = claims
            .profile
            .preferred_username
            .as_deref()
            .unwrap_or_else(|| claims.subject.as_str());
        self.accounts
            .claimed_in(&held, name, external, context)
            .await?;
        Ok(ExternalSignIn::SignedIn {
            first_factor: FirstFactor::provider(held.account()),
            how: SignedInHow::Claimed,
            return_path: flow.return_path().to_owned(),
        })
    }
}

/// Whether `prepared` is the authoritative-email method of this sign-in's provider and issuer.
fn prepared_by_email(
    prepared: Option<&PreparedMethod>,
    flow: &LoginFlow,
    claims: &Claims<'_>,
) -> bool {
    matches!(
        prepared,
        Some(PreparedMethod::AuthoritativeEmail { provider, issuer })
            if *provider == flow.provider() && issuer.as_str() == claims.namespace.as_str()
    )
}

/// Whether the provider, as locked now, still allows the claim judged with `evidence`: the
/// address within its domain list, the same evidence, and claim ids from the same issuer.
fn still_claims(policy: &ProviderPolicy, claims: &Claims<'_>, evidence: Evidence) -> bool {
    let address = claims.email.as_ref().map_or(Ok(Evidence::None), |email| {
        if policy.admits(email) {
            Ok(policy.evidence(claims.profile, email))
        } else {
            Err(())
        }
    });
    address == Ok(evidence)
        && policy
            .claims
            .as_ref()
            .is_some_and(|source| source.issuer == claims.namespace.as_str())
}

const fn rejected(why: ExternalRejection) -> ExternalSignIn {
    ExternalSignIn::Rejected(why)
}
