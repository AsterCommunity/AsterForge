//! Accounts prepared in advance (K9, design §2.7): [`ClaimMethod`], the [`ClaimSteps`] that
//! `AccountFlows::administer_in`, `delete_account_in` and `create_prepared_in` take, and
//! [`ExternalFlows::create_prepared_in`]. The claim itself is in the callback.

use aster_forge_auth::AuthTxn;
use aster_forge_auth::accounts::Account;
use aster_forge_auth::flows::{AdminSteps, ClaimKind, FlowError, PreparedCreated, StepEvent, seal};
use aster_forge_auth::stage::{Flow, NoAccount, Open, Provider};
use aster_forge_db::{DatabaseErrorKind, DbError};
use aster_forge_validation::email::NormalizedEmail;
use aster_forge_validation::identity::username::Username;

use super::policy::{ProviderLock, ProviderPolicy};
use super::{ExternalFlowError, ExternalFlows, ExternalHooks};
use crate::flow::ExternalId;
use crate::store::prepared::PreparedMethod;
use crate::store::{ExternalAuthStoreError, IdentityNamespace, IdentitySubject, ProviderId};

/// How a prepared account is claimed (design §2.7), as the administrator chooses it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClaimMethod {
    /// The immutable id the provider `provider` reports for the person; its kind and issuer are
    /// the provider's ([`ProviderPolicy::claims`]). Any account, administrators included.
    ExternalId {
        /// The provider the id is looked up at.
        provider: ProviderId,
        /// The id (an OIDC `sub`, a GitHub `id`, an Entra `oid`).
        id: String,
    },
    /// The provider `provider`, authoritative for the address's exact domain: ordinary accounts
    /// only (the product's `may_administer_in` and `admits_in` refuse an administrator's).
    AuthoritativeEmail {
        /// The provider.
        provider: ProviderId,
    },
}

impl ClaimMethod {
    /// Its kind, as the account kernel sees it.
    #[must_use]
    pub const fn kind(&self) -> ClaimKind {
        match self {
            Self::ExternalId { .. } => ClaimKind::ExternalId,
            Self::AuthoritativeEmail { .. } => ClaimKind::AuthoritativeEmail,
        }
    }

    const fn provider(&self) -> ProviderId {
        match self {
            Self::ExternalId { provider, .. } | Self::AuthoritativeEmail { provider } => *provider,
        }
    }
}

/// Why a claim method can't work (m12): refused when it is chosen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unworkable {
    /// The provider is gone or off.
    ProviderUnavailable,
    /// The provider reports no claim ids (generic `OAuth2`, QQ, a configured subject claim, a
    /// multi-tenant Microsoft provider).
    CannotClaim,
    /// The provider isn't authoritative for the address's exact domain.
    NotAuthoritative,
    /// The id is linked to another account already.
    IdLinked,
    /// Another account is prepared for the id.
    IdPrepared,
    /// The id is empty or longer than an identity's subject.
    InvalidId,
}

/// The longest id a claim compares (an identity's subject).
const ID_MAX_BYTES: usize = 255;

/// The method of `method` for the account with `email`, judged on `policy` (the provider as
/// locked): its stored form, or why it can't work. The id's link is checked apart.
fn resolve(
    policy: Option<&ProviderPolicy>,
    method: &ClaimMethod,
    email: &str,
) -> Result<PreparedMethod, Unworkable> {
    let policy = policy.ok_or(Unworkable::ProviderUnavailable)?;
    let source = policy.claims.as_ref().ok_or(Unworkable::CannotClaim)?;
    match method {
        ClaimMethod::ExternalId { id, .. } => {
            if id.is_empty() || id.len() > ID_MAX_BYTES {
                return Err(Unworkable::InvalidId);
            }
            Ok(PreparedMethod::ExternalId(ExternalId {
                kind: source.kind,
                issuer: source.issuer.clone(),
                id: id.clone(),
            }))
        }
        ClaimMethod::AuthoritativeEmail { provider } => {
            let domain = email.rsplit_once('@').map_or("", |(_, domain)| domain);
            if !policy
                .authoritative_domains
                .iter()
                .any(|authoritative| authoritative == domain)
            {
                return Err(Unworkable::NotAuthoritative);
            }
            Ok(PreparedMethod::AuthoritativeEmail {
                provider: *provider,
                issuer: source.issuer.clone(),
            })
        }
    }
}

/// The steps of an administrative change in `ExternalFlows`' tables: the prepared sign-in.
/// [`ExternalFlows::steps`] for every change, [`ExternalFlows::steps_for`] for a reset of the
/// sign-in with its method.
pub struct ClaimSteps<'a, H: ExternalHooks> {
    flows: &'a ExternalFlows<H>,
    method: Option<&'a ClaimMethod>,
}

impl<H: ExternalHooks> seal::Sealed for ClaimSteps<'_, H> {}

impl<H: ExternalHooks> AdminSteps<H> for ClaimSteps<'_, H> {
    async fn at_flow(
        &self,
        txn: &AuthTxn<'_, Flow>,
        _target: &Account,
        event: StepEvent,
    ) -> Result<(), FlowError<H::Error>> {
        // Written at the provider's stage, once the method is resolved under its lock; a
        // password set or a deletion ends the claim here.
        if matches!(event, StepEvent::PasswordSet | StepEvent::Deleted) {
            self.flows
                .stores
                .identities
                .unprepare_in(txn)
                .await
                .map_err(FlowError::Database)?;
        }
        Ok(())
    }

    async fn at_provider(
        &self,
        txn: &AuthTxn<'_, Provider>,
        target: &Account,
        event: StepEvent,
    ) -> Result<bool, FlowError<H::Error>> {
        if !matches!(event, StepEvent::Prepared | StepEvent::ResetSignIn) {
            return Ok(true);
        }
        let Some(method) = self.method else {
            return Ok(false);
        };
        let flows = self.flows;
        let policy = flows
            .hooks
            .lock_provider_in(txn, method.provider(), ProviderLock::Exclusive)
            .await
            .map_err(FlowError::Hook)?
            .filter(|policy| policy.enabled);
        let Ok(prepared) = resolve(policy.as_ref(), method, target.email()) else {
            return Ok(false);
        };
        if flows
            .linked_elsewhere(&txn.transaction(), &prepared, target)
            .await
            .map_err(store_error)?
        {
            return Ok(false);
        }
        flows
            .stores
            .identities
            .prepare_in(txn, &prepared)
            .await
            .map_err(FlowError::Database)
    }
}

/// A store's error as the account flows report it: its database error, or an unreadable row.
fn store_error<E>(error: ExternalAuthStoreError) -> FlowError<E> {
    match error {
        ExternalAuthStoreError::Database(error) => FlowError::Database(error),
        _ => FlowError::Database(DbError::Inferred {
            kind: DatabaseErrorKind::IntegrityConstraint,
            what: "an external identity row is unreadable",
        }),
    }
}

impl<H: ExternalHooks> ExternalFlows<H> {
    /// The steps for an administrative change without a claim method: a temporary password or a
    /// deletion removes the prepared sign-in. A reset of the sign-in with them is refused
    /// ([`FlowError::ClaimUnworkable`]): use [`Self::steps_for`].
    #[must_use]
    pub const fn steps(&self) -> ClaimSteps<'_, H> {
        ClaimSteps {
            flows: self,
            method: None,
        }
    }

    /// The steps for a reset of the sign-in claimed by `method`: under the provider's exclusive
    /// lock, the method is checked and the prepared sign-in written.
    #[must_use]
    pub const fn steps_for<'a>(&'a self, method: &'a ClaimMethod) -> ClaimSteps<'a, H> {
        ClaimSteps {
            flows: self,
            method: Some(method),
        }
    }

    /// Whether `method` would work for an account with `email`, read without a lock: for the
    /// administrator's form, before the transaction (which checks again under the provider's
    /// exclusive lock and rolls back with [`FlowError::ClaimUnworkable`]).
    ///
    /// # Errors
    ///
    /// The hook's or a store's error.
    pub async fn claim_method_workable(
        &self,
        method: &ClaimMethod,
        email: &NormalizedEmail,
    ) -> Result<Result<(), Unworkable>, ExternalFlowError<H::Error>> {
        let policy = aster_forge_db::transaction::with_transaction(
            &aster_forge_auth::AuthConnection::new(&self.stores.db),
            async |auth| {
                let auth: AuthTxn<'_, Provider, NoAccount> = auth.advance();
                self.hooks
                    .lock_provider_in(&auth, method.provider(), ProviderLock::Shared)
                    .await
                    .map_err(ExternalFlowError::Hook)
            },
        )
        .await?
        .filter(|policy| policy.enabled);
        let prepared = match resolve(policy.as_ref(), method, email.as_str()) {
            Ok(prepared) => prepared,
            Err(why) => return Ok(Err(why)),
        };
        if let PreparedMethod::ExternalId(id) = &prepared
            && self
                .stores
                .identities
                .prepared_for(&self.stores.db, id)
                .await?
                .is_some()
        {
            return Ok(Err(Unworkable::IdPrepared));
        }
        if self.linked_any(&self.stores.db, &prepared).await? {
            return Ok(Err(Unworkable::IdLinked));
        }
        Ok(Ok(()))
    }

    /// An account prepared in advance by an administrator (design §2.7): created awaiting its
    /// claim, without a password, its prepared sign-in written under the provider's exclusive
    /// lock with `method` checked (unworkable: [`FlowError::ClaimUnworkable`], rolled back). The
    /// product decides who may prepare, sets the profile on the returned lock (administrators
    /// only by [`ClaimMethod::ExternalId`]) and audits the creation.
    ///
    /// # Errors
    ///
    /// A store's or a hook's error; return it so the transaction rolls back.
    pub async fn create_prepared_in<'t>(
        &self,
        auth: AuthTxn<'t, Open, NoAccount>,
        username: &Username,
        email: &NormalizedEmail,
        method: &ClaimMethod,
    ) -> Result<PreparedCreated<'t>, ExternalFlowError<H::Error>> {
        Ok(self
            .accounts
            .create_prepared_in(auth, username, email, &self.steps_for(method))
            .await?)
    }

    /// Whether the external id of `prepared` is linked to an account other than `target`. An
    /// Entra `oid` isn't an identity key (`sub` is): not checked.
    async fn linked_elsewhere(
        &self,
        conn: &impl sea_orm::ConnectionTrait,
        prepared: &PreparedMethod,
        target: &Account,
    ) -> Result<bool, ExternalAuthStoreError> {
        let PreparedMethod::ExternalId(id) = prepared else {
            return Ok(false);
        };
        Ok(self
            .linked_account(conn, id)
            .await?
            .is_some_and(|account| account != target.id()))
    }

    /// Whether the external id of `prepared` is linked to any account.
    async fn linked_any(
        &self,
        conn: &impl sea_orm::ConnectionTrait,
        prepared: &PreparedMethod,
    ) -> Result<bool, ExternalAuthStoreError> {
        let PreparedMethod::ExternalId(id) = prepared else {
            return Ok(false);
        };
        Ok(self.linked_account(conn, id).await?.is_some())
    }

    async fn linked_account(
        &self,
        conn: &impl sea_orm::ConnectionTrait,
        id: &ExternalId,
    ) -> Result<Option<aster_forge_auth::AccountId>, ExternalAuthStoreError> {
        if id.kind == crate::flow::IdKind::EntraOid {
            return Ok(None);
        }
        let (Ok(namespace), Ok(subject)) = (
            IdentityNamespace::new(id.issuer.clone()),
            IdentitySubject::new(id.id.clone()),
        ) else {
            return Ok(None);
        };
        Ok(self
            .stores
            .identities
            .find_on(conn, &namespace, &subject)
            .await?
            .map(|identity| identity.account))
    }
}
