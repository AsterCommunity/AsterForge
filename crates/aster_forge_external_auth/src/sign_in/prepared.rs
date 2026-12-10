//! Accounts prepared in advance (K9, design §2.7): the [`ClaimSteps`] the product builds its
//! `AccountFlows` with, and [`ExternalFlows::claim_method_workable`]. Preparing is
//! `AccountFlows::create_prepared_in`; the claim is in the callback.

use std::sync::Arc;

use aster_forge_auth::accounts::Account;
use aster_forge_auth::flows::{AdminSteps, ClaimMethod, FlowError, StepEvent};
use aster_forge_auth::stage::{Flow, NoAccount, Provider};
use aster_forge_auth::{AccountId, AuthTxn};
use aster_forge_db::{DatabaseErrorKind, DbError};
use aster_forge_validation::email::NormalizedEmail;

use super::policy::{ProviderLock, ProviderPolicy};
use super::{ExternalFlowError, ExternalFlows, ExternalHooks, ExternalStores};
use crate::flow::{ExternalId, IdKind};
use crate::store::prepared::PreparedMethod;
use crate::store::{
    ExternalAuthStoreError, ExternalIdentityStore, IdentityNamespace, IdentitySubject, ProviderId,
};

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
    /// Another account awaiting its claim is prepared for the id.
    IdPrepared,
    /// Not an id of the provider's kind: an Entra object id is a UUID, a GitHub id is a number,
    /// and none is empty or longer than an identity's subject.
    InvalidId,
}

/// The longest id a claim compares (an identity's subject).
const ID_MAX_BYTES: usize = 255;

/// `id` in the form the driver reports ids of `kind`: an Entra object id as a lowercase UUID, a
/// GitHub id as its digits; `None` when it isn't one.
pub(super) fn normalized_id(kind: IdKind, id: &str) -> Option<String> {
    let id = id.trim();
    if id.is_empty() || id.len() > ID_MAX_BYTES {
        return None;
    }
    match kind {
        IdKind::OidcSub => Some(id.to_owned()),
        IdKind::GithubId => id
            .bytes()
            .all(|byte| byte.is_ascii_digit())
            .then(|| id.to_owned()),
        IdKind::EntraOid => {
            let id = id.to_ascii_lowercase();
            let uuid = id.len() == 36
                && id.char_indices().all(|(index, ch)| {
                    if matches!(index, 8 | 13 | 18 | 23) {
                        ch == '-'
                    } else {
                        ch.is_ascii_hexdigit()
                    }
                });
            uuid.then_some(id)
        }
    }
}

/// The preparation of `method` for the account with `email`, judged on `policy` (the provider
/// as locked), or why it can't work. Whether the id is linked or prepared is checked apart.
fn resolve(
    policy: Option<&ProviderPolicy>,
    method: &ClaimMethod<'_>,
    email: &str,
) -> Result<PreparedMethod, Unworkable> {
    let policy = policy.ok_or(Unworkable::ProviderUnavailable)?;
    let source = policy.claims.as_ref().ok_or(Unworkable::CannotClaim)?;
    match method {
        ClaimMethod::ExternalId { id, .. } => {
            let id = normalized_id(source.kind, id).ok_or(Unworkable::InvalidId)?;
            Ok(PreparedMethod::ExternalId(ExternalId {
                kind: source.kind,
                issuer: source.issuer.clone(),
                id,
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
                provider: ProviderId::new(*provider),
                issuer: source.issuer.clone(),
            })
        }
    }
}

/// The administrative steps of a product with external sign-in: an account's preparation,
/// written under the provider's exclusive lock (a preparation, a reset of the sign-in) and
/// removed with a temporary password, a deletion, or (by authority) a new address. Built once,
/// for `AccountFlows::new`; `ExternalFlows::new` takes only flows built with it.
pub struct ClaimSteps<H: ExternalHooks> {
    identities: ExternalIdentityStore,
    hooks: Arc<H>,
}

impl<H: ExternalHooks> Clone for ClaimSteps<H> {
    fn clone(&self) -> Self {
        Self {
            identities: self.identities.clone(),
            hooks: Arc::clone(&self.hooks),
        }
    }
}

impl<H: ExternalHooks> ClaimSteps<H> {
    /// The steps over `stores`' identity tables, locking providers through `hooks` (the
    /// product's one hooks value, as `ExternalFlows::new` takes it).
    #[must_use]
    pub fn new(stores: &ExternalStores, hooks: Arc<H>) -> Self {
        Self {
            identities: stores.identities.clone(),
            hooks,
        }
    }
}

impl<H: ExternalHooks> AdminSteps<H> for ClaimSteps<H> {
    async fn at_flow(
        &self,
        txn: &AuthTxn<'_, Flow>,
        _target: &Account,
        event: StepEvent<'_>,
    ) -> Result<(), FlowError<H::Error>> {
        let identities = &self.identities;
        match event {
            // Written at the provider's stage, once the method is resolved under its lock.
            StepEvent::Prepared(_) | StepEvent::ResetSignIn(_) => Ok(()),
            StepEvent::PasswordSet | StepEvent::Deleted => identities
                .unprepare_in(txn)
                .await
                .map_err(FlowError::Database),
            // The authority vouched for the former address only.
            StepEvent::EmailChanged => {
                let prepared = identities
                    .prepared_of(&txn.transaction(), txn.account())
                    .await
                    .map_err(FlowError::Database)?;
                if matches!(prepared, Some(PreparedMethod::AuthoritativeEmail { .. })) {
                    identities
                        .unprepare_in(txn)
                        .await
                        .map_err(FlowError::Database)?;
                }
                Ok(())
            }
        }
    }

    async fn at_provider(
        &self,
        txn: &AuthTxn<'_, Provider>,
        target: &Account,
        event: StepEvent<'_>,
    ) -> Result<bool, FlowError<H::Error>> {
        let (StepEvent::Prepared(method) | StepEvent::ResetSignIn(method)) = event else {
            return Ok(true);
        };
        let policy = self
            .hooks
            .lock_provider_in(
                txn,
                ProviderId::new(method.provider()),
                ProviderLock::Exclusive,
            )
            .await
            .map_err(FlowError::Hook)?
            .filter(|policy| policy.enabled);
        let Ok(prepared) = resolve(policy.as_ref(), &method, target.email()) else {
            return Ok(false);
        };
        let db = txn.transaction();
        if linked_account(&self.identities, &db, &prepared)
            .await
            .map_err(store_error)?
            .is_some_and(|account| account != target.id())
        {
            return Ok(false);
        }
        self.identities
            .prepare_in(txn, &prepared)
            .await
            .map_err(FlowError::Database)
    }
}

/// The account the external id of `prepared` is linked to, by a locking read on `conn` (shared:
/// a link committed after the transaction's snapshot is seen). An Entra `oid` isn't an identity
/// key (`sub` is): not found, so two applications' pairwise `sub`s of one person can link to
/// two accounts (O75's residual).
async fn linked_account(
    identities: &ExternalIdentityStore,
    conn: &impl aster_forge_db::transaction::InTransaction,
    prepared: &PreparedMethod,
) -> Result<Option<AccountId>, ExternalAuthStoreError> {
    let PreparedMethod::ExternalId(id) = prepared else {
        return Ok(None);
    };
    if id.kind == IdKind::EntraOid {
        return Ok(None);
    }
    let (Ok(namespace), Ok(subject)) = (
        IdentityNamespace::new(id.issuer.clone()),
        IdentitySubject::new(id.id.clone()),
    ) else {
        return Ok(None);
    };
    Ok(identities
        .find_shared_in(conn, &namespace, &subject)
        .await?
        .map(|identity| identity.account))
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
    /// Whether `method` would work for an account with `email`, for the administrator's form,
    /// in a transaction of its own (the provider locked shared): `Err` with the reason. The
    /// preparation checks again under the provider's exclusive lock and rolls back with
    /// [`FlowError::ClaimUnworkable`].
    ///
    /// # Errors
    ///
    /// The hook's or a store's error.
    pub async fn claim_method_workable(
        &self,
        method: ClaimMethod<'_>,
        email: &NormalizedEmail,
    ) -> Result<Result<(), Unworkable>, ExternalFlowError<H::Error>> {
        let identities = &self.stores.identities;
        aster_forge_db::transaction::with_transaction(
            &aster_forge_auth::AuthConnection::new(&self.stores.db),
            async |auth| {
                let auth: AuthTxn<'_, Provider, NoAccount> = auth.advance();
                let policy = self
                    .hooks
                    .lock_provider_in(
                        &auth,
                        ProviderId::new(method.provider()),
                        ProviderLock::Shared,
                    )
                    .await
                    .map_err(ExternalFlowError::Hook)?
                    .filter(|policy| policy.enabled);
                let prepared = match resolve(policy.as_ref(), &method, email.as_str()) {
                    Ok(prepared) => prepared,
                    Err(why) => return Ok(Err(why)),
                };
                let db = auth.transaction();
                if let PreparedMethod::ExternalId(id) = &prepared
                    && identities.prepared_for(&db, id).await?.is_some()
                {
                    return Ok(Err(Unworkable::IdPrepared));
                }
                if linked_account(identities, &db, &prepared).await?.is_some() {
                    return Ok(Err(Unworkable::IdLinked));
                }
                Ok(Ok(()))
            },
        )
        .await
    }
}
