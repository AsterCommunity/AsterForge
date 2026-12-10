//! The external sign-in kernel (feature `flows`): [`ExternalFlows`].
//!
//! A sign-in through a provider is three steps, two of them Forge's:
//!
//! 1. [`ExternalFlows::start_login`] asks the driver for the authorization URL and keeps the
//!    login flow, bound to the browser by a `__Host-` cookie value ([`LoginStart`]).
//! 2. [`ExternalFlows::begin_callback`] consumes that flow for the callback, in the browser that
//!    started it ([`LoginCallback`]); the product exchanges the code with the driver, with no
//!    transaction open.
//! 3. [`ExternalFlows::finish_callback`] decides with the profile the driver returned
//!    ([`ExternalSignIn`]), in a transaction that locks the account, then the product's provider
//!    row ([`ExternalHooks::lock_provider_in`], the `Provider` stage), then the identity.
//!
//! An account is created only from an address the provider is authoritative for (proven) or
//! reports verified (assumed); never from one it does not vouch for (the mail step, K8). A
//! provider address never links to an existing account: its owner signs in and links.

use aster_forge_auth::AuthTxn;
use aster_forge_auth::accounts::{AccountStore, AccountStoreError};
use aster_forge_auth::flows::{AccountFlows, AccountHooks, FlowError};
use aster_forge_auth::stage::Provider;
use aster_forge_auth::verification::{CooldownStore, VerificationTokenStore};
use aster_forge_db::DbError;
use aster_forge_db::retry::RetryConfig;
use aster_forge_tasks::TaskWakeup;
use aster_forge_validation::identity::username::UsernamePolicy;
use sea_orm::DatabaseConnection;
use std::future::Future;

use crate::store::{
    ExternalAuthFlowStore, ExternalAuthStoreError, ExternalIdentityStore, ProviderId,
};

mod callback;
mod claim;
mod create;
mod link;
mod mail_step;
mod policy;
mod prepared;
mod start;
#[cfg(all(test, feature = "migrations"))]
mod tests;

pub use callback::{ExternalRejection, ExternalSignIn, PendingLink, SignedInHow};
pub use link::{LinkCompletion, LinkDescription, NotLinked};
pub use mail_step::{EXTERNAL_MAIL_STEP, MailStepConfirmation, MailStepRejection, MailStepRequest};
pub use policy::{AccountCreation, ProviderLock, ProviderPolicy};
pub use prepared::{ClaimSteps, Unworkable};
pub use start::{BrowserProofs, LoginCallback, LoginStart, MAX_BROWSER_PROOFS};

/// The product's part of the external sign-in, beside its account hooks (one implementation).
pub trait ExternalHooks: AccountHooks {
    /// Locks the product's provider row `provider` (`mode`: shared for a sign-in, exclusive for
    /// preparing an account in K9) and reads it again, at the `Provider` stage of the lock order,
    /// just before the identity rows: a sign-in and a change to the provider can't miss each
    /// other (G1). `None` when it is gone. Return its current policy, whatever the callback's
    /// redirect saw.
    fn lock_provider_in<H: aster_forge_auth::stage::Holder>(
        &self,
        txn: &AuthTxn<'_, Provider, H>,
        provider: ProviderId,
        mode: ProviderLock,
    ) -> impl Future<Output = Result<Option<ProviderPolicy>, Self::Error>> + Send;
}

/// The stores the external flows use, from one `ForgeReady`.
#[derive(Clone, Debug)]
pub struct ExternalStores {
    db: DatabaseConnection,
    accounts: AccountStore,
    identities: ExternalIdentityStore,
    flows: ExternalAuthFlowStore,
    tokens: VerificationTokenStore,
    cooldowns: CooldownStore,
    mail_wakeup: TaskWakeup,
}

impl ExternalStores {
    /// The stores of `ready`, which verified the account, verification and external auth tables
    /// on `db`, with the product's `accounts`, `tokens` and `cooldowns` stores (the mail step's
    /// link and allowances) and the outbox consumer's `mail_wakeup`.
    ///
    /// # Errors
    ///
    /// `StoreNotReady` when `ready` lacks a store's tables.
    pub fn connect(
        db: &DatabaseConnection,
        ready: &aster_forge_db::schema::ForgeReady,
        accounts: AccountStore,
        tokens: VerificationTokenStore,
        cooldowns: CooldownStore,
        mail_wakeup: TaskWakeup,
    ) -> Result<Self, aster_forge_db::schema::StoreNotReady> {
        use aster_forge_db::schema::ForgeStore as _;
        Ok(Self {
            db: db.clone(),
            accounts,
            identities: ExternalIdentityStore::connect(ready, ())?,
            flows: ExternalAuthFlowStore::connect(ready, ())?,
            tokens,
            cooldowns,
            mail_wakeup,
        })
    }

    /// Deletes up to `limit` expired login and pending flows (upkeep: run it periodically), in
    /// batches, each on its own; how many it deleted.
    ///
    /// # Errors
    ///
    /// The store's error; flows deleted before it stay deleted.
    pub async fn delete_expired_flows(
        &self,
        limit: std::num::NonZeroU32,
    ) -> Result<u64, ExternalAuthStoreError> {
        self.flows.delete_expired(limit).await
    }
}

/// The external sign-in flows. Cheap to clone.
pub struct ExternalFlows<H: ExternalHooks> {
    stores: ExternalStores,
    accounts: AccountFlows<H, ClaimSteps<H>>,
    hooks: std::sync::Arc<H>,
    usernames: UsernamePolicy,
    retry: RetryConfig,
}

impl<H: ExternalHooks> Clone for ExternalFlows<H> {
    fn clone(&self) -> Self {
        Self {
            stores: self.stores.clone(),
            accounts: self.accounts.clone(),
            hooks: self.hooks.clone(),
            usernames: self.usernames,
            retry: self.retry,
        }
    }
}

impl<H: ExternalHooks> ExternalFlows<H> {
    /// The flows over `stores`, creating accounts through `accounts` (the product's account
    /// flows, whose hooks write the profile) with usernames of `usernames`, and asking `hooks`
    /// (the same implementation) for the provider.
    #[must_use]
    pub fn new(
        stores: ExternalStores,
        accounts: AccountFlows<H, ClaimSteps<H>>,
        hooks: std::sync::Arc<H>,
        usernames: UsernamePolicy,
    ) -> Self {
        Self {
            stores,
            accounts,
            hooks,
            usernames,
            retry: RetryConfig::deadlock(),
        }
    }
}

/// Why an external flow failed. Nothing was written, unless a database error says the commit's
/// outcome is unknown.
#[derive(Debug, thiserror::Error)]
pub enum ExternalFlowError<E> {
    /// The external auth store failed.
    #[error("the external auth store failed")]
    Store(#[from] ExternalAuthStoreError),
    /// The account store failed.
    #[error("the account store failed")]
    Accounts(#[from] AccountStoreError),
    /// The account flows failed (creating the account, proving its address).
    #[error("the account flows failed")]
    Flow(#[from] FlowError<E>),
    /// The product's hook failed.
    #[error("the product's external auth hook failed")]
    Hook(#[source] E),
    /// A transaction failed.
    #[error("the external sign-in transaction failed")]
    Database(#[from] DbError),
    /// The verification token store failed (the mail step's link).
    #[error("the verification token store failed")]
    Tokens(#[from] aster_forge_auth::verification::VerificationStoreError),
    /// The cooldown store failed (the mail step's allowances).
    #[error("the cooldown store failed")]
    Cooldowns(#[from] aster_forge_auth::verification::CooldownStoreError),
    /// The driver failed (starting the authorization).
    #[error("the provider's driver failed")]
    Driver(#[from] crate::ExternalAuthError),
}

impl<E: std::error::Error> ExternalFlowError<E> {
    /// Whether retrying the transaction may succeed (a deadlock, a lost uniqueness race), with
    /// `hook` judging the product's errors.
    pub(crate) fn is_retryable(&self, hook: impl Fn(&E) -> bool) -> bool {
        match self {
            Self::Store(ExternalAuthStoreError::Database(error)) | Self::Database(error) => {
                error.is_retryable()
            }
            Self::Accounts(error) => error.is_retryable(),
            Self::Flow(error) => error.is_retryable(&hook),
            Self::Hook(error) => hook(error),
            Self::Tokens(aster_forge_auth::verification::VerificationStoreError::Database(
                error,
            ))
            | Self::Cooldowns(aster_forge_auth::verification::CooldownStoreError::Database(
                error,
            )) => error.is_retryable(),
            Self::Store(_) | Self::Driver(_) | Self::Tokens(_) | Self::Cooldowns(_) => false,
        }
    }
}
