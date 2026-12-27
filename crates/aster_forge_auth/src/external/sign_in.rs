//! The external sign-in kernel (feature `external`): [`ExternalFlows`].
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
//!    row ([`ExternalHooks::lock_provider_in`], the `Provider` stage), then the identity. Signed
//!    in, the answer carries the proof the session's cookies take
//!    ([`SourceChecked`](crate::browser::SourceChecked)): the source check refuses the provider's
//!    redirect, and the flow taken in step 2 proves the browser instead.
//!
//! An account is created only from an address the provider is authoritative for (proven) or
//! reports verified (assumed); never from one it does not vouch for (the mail step, K8). A
//! provider address never links to an existing account: its owner signs in and links.

use crate::accounts::AccountStoreError;
use crate::flows::{AccountFlows, AccountHooks, FlowError};
use crate::sessions::HeldSession;
use crate::stage::{Identity, Provider};
use aster_forge_db::DbError;
use aster_forge_db::retry::RetryConfig;
use aster_forge_db::transaction::TransactionRef;
use std::future::Future;

use crate::external::store::{
    ExternalAuthFlowStore, ExternalAuthStoreError, ExternalIdentityStore, ProviderId,
};

mod callback;
mod create;
mod link;
mod mail_step;
mod policy;
mod start;
#[cfg(all(test, feature = "migrations"))]
mod tests;
mod unlink;

pub use callback::{ExternalRejection, ExternalSignIn, PendingLink, SignedInHow};
pub use link::{LinkCompletion, LinkDescription, NotLinked, ReportedAddress};
pub use mail_step::{EXTERNAL_MAIL_STEP, MailStepConfirmation, MailStepRejection, MailStepRequest};
pub use policy::{AccountCreation, MailAvailability, ProviderPolicy};
pub use start::{LoginCallback, LoginStart};

/// The product's part of the external sign-in, beside its account hooks (one implementation).
/// Like every async hook, it can be written as an `async fn` in the product's impl.
pub trait ExternalHooks: AccountHooks {
    /// Locks the product's provider row `provider` shared (`FOR SHARE`: concurrent sign-ins don't
    /// wait for each other, a change to the provider waits for them) and reads it again, in `txn`,
    /// at the `Provider` stage of the lock order, just before the identity rows: a sign-in and a
    /// change to the provider can't miss each other (G1). `None` when it is gone. Return its
    /// current policy, whatever the callback's redirect saw.
    ///
    /// Forge keeps the lock order up to this point (with or without an account held) and hands
    /// the hook only the transaction, for the product's own statement on its provider row: no
    /// Forge store takes the `Provider` stage, so a witness here would carry nothing but whether
    /// an account is held, which the hook has no use for.
    fn lock_provider_in(
        &self,
        txn: TransactionRef<'_>,
        provider: ProviderId,
    ) -> impl Future<Output = Result<Option<ProviderPolicy>, Self::Error>> + Send;

    /// Deletes the product's provider row `provider` in `txn`, for
    /// [`ExternalFlows::delete_provider_in`], at the `Provider` stage: the delete takes the row
    /// exclusively, after the sign-ins holding it shared ([`Self::lock_provider_in`]), and Forge
    /// deletes the provider's identities right after it. `false` when there was no such row.
    fn delete_provider_row_in(
        &self,
        txn: TransactionRef<'_>,
        provider: ProviderId,
    ) -> impl Future<Output = Result<bool, Self::Error>> + Send;
}

/// The external sign-in's own stores: linked identities and the login and pending flows. The
/// account, link and allowance stores and the outbox wakeup are the account flows'. `Debug` names
/// the stores and nothing they hold.
#[derive(Clone, Debug)]
pub struct ExternalStores {
    identities: ExternalIdentityStore,
    flows: ExternalAuthFlowStore,
}

impl ExternalStores {
    /// The stores of `ready`, which verified the external auth tables
    /// (`external::store::migrations`, feature `migrations`). `ready` must be the one the account flows' stores
    /// ([`crate::flows::FlowStores::connect`]) came from: the kernel's transactions run on the
    /// account flows' database and its unlocked reads on these stores', so both must be the same
    /// database.
    ///
    /// # Errors
    ///
    /// `StoreNotReady` when `ready` lacks a store's tables.
    pub fn connect(
        ready: &aster_forge_db::schema::ForgeReady,
    ) -> Result<Self, aster_forge_db::schema::StoreNotReady> {
        use aster_forge_db::schema::ForgeStore as _;
        Ok(Self {
            identities: ExternalIdentityStore::connect(ready, ())?,
            flows: ExternalAuthFlowStore::connect(ready, ())?,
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

/// The external sign-in flows, over the product's one [`AccountFlows`]: its hooks (which are
/// also the [`ExternalHooks`]), stores, username policy and mail wakeup. Cheap to clone. `Debug`,
/// as [`AccountFlows`]'s, names the parts and nothing they hold (no hook, key or connection), for
/// any `H`.
pub struct ExternalFlows<H: ExternalHooks> {
    stores: ExternalStores,
    accounts: AccountFlows<H>,
    retry: RetryConfig,
}

impl<H: ExternalHooks> std::fmt::Debug for ExternalFlows<H> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ExternalFlows")
            .field("stores", &self.stores)
            .field("accounts", &self.accounts)
            .finish_non_exhaustive()
    }
}

impl<H: ExternalHooks> Clone for ExternalFlows<H> {
    fn clone(&self) -> Self {
        Self {
            stores: self.stores.clone(),
            accounts: self.accounts.clone(),
            retry: self.retry,
        }
    }
}

impl<H: ExternalHooks> ExternalFlows<H> {
    /// The flows over `stores`, with the product's `accounts` flows: their hooks answer for the
    /// provider and write the profile, their policy names the accounts it creates.
    #[must_use]
    pub fn new(stores: ExternalStores, accounts: AccountFlows<H>) -> Self {
        Self {
            stores,
            accounts,
            retry: RetryConfig::deadlock(),
        }
    }

    /// Deletes the product's provider `provider` and every identity linked through it, in the
    /// product's transaction, under the account and live session `held` locks: the product locked
    /// both with `AccountStore::lock_session` (with the recency its route asks for), and Forge
    /// moves to the provider and identity stages itself. It takes a [`HeldSession`] like
    /// [`Self::unlink_in`]: a bare `Held` or `AuthTxn` does not compile.
    ///
    /// ```compile_fail,E0308
    /// use aster_forge_auth::AuthTxn;
    /// use aster_forge_auth::external::sign_in::{ExternalFlows, ExternalHooks};
    /// use aster_forge_auth::stage::{NoAccount, Open};
    ///
    /// fn call<H: ExternalHooks>(flows: &ExternalFlows<H>, auth: AuthTxn<'_, Open, NoAccount>) {
    ///     let _ = flows.delete_provider_in(auth, todo!());
    /// }
    /// ```
    ///
    /// ```
    /// use aster_forge_auth::external::sign_in::{ExternalFlows, ExternalHooks};
    /// use aster_forge_auth::sessions::HeldSession;
    ///
    /// fn call<H: ExternalHooks>(flows: &ExternalFlows<H>, held: HeldSession<'_>) {
    ///     let _ = flows.delete_provider_in(held, todo!());
    /// }
    /// ```
    ///
    /// The product's row goes first ([`ExternalHooks::delete_provider_row_in`]), then the
    /// identities, the order a sign-in through the provider takes them. A sign-in that held the
    /// row finished first and its identity goes too; a later one finds the provider gone. So no
    /// identity survives to bind its subject to an old account through a provider created again
    /// with the same id. Answers whether the product had the row; the identities go either way.
    ///
    /// # Errors
    ///
    /// [`ExternalFlowError::Hook`] and [`ExternalFlowError::Store`]; return them from the
    /// callback.
    pub async fn delete_provider_in(
        &self,
        held: HeldSession<'_>,
        provider: ProviderId,
    ) -> Result<bool, ExternalFlowError<H::Error>> {
        let held = held.into_held().advance::<Provider>();
        let found = self
            .accounts
            .hooks()
            .delete_provider_row_in(held.auth().transaction(), provider)
            .await
            .map_err(ExternalFlowError::Hook)?;
        let identities = held.advance::<Identity>().into_auth();
        self.stores
            .identities
            .delete_for_provider_in(&identities, provider)
            .await?;
        Ok(found)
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
    Tokens(#[from] crate::verification::VerificationStoreError),
    /// The cooldown store failed (the mail step's allowances).
    #[error("the cooldown store failed")]
    Cooldowns(#[from] crate::verification::CooldownStoreError),
    /// The driver failed (starting the authorization).
    #[error("the provider's driver failed")]
    Driver(#[from] aster_forge_external_auth::ExternalAuthError),
}

impl<E: std::error::Error> ExternalFlowError<E> {
    /// Whether retrying the transaction may succeed (a deadlock, a lost uniqueness race), with
    /// `hook` judging the product's errors.
    pub(crate) fn is_retryable(&self, hook: impl Fn(&E) -> bool) -> bool {
        match self {
            Self::Store(ExternalAuthStoreError::Database(error))
            | Self::Database(error)
            | Self::Tokens(crate::verification::VerificationStoreError::Database(error))
            | Self::Cooldowns(crate::verification::CooldownStoreError::Database(error)) => {
                error.is_retryable()
            }
            Self::Accounts(error) => error.is_retryable(),
            Self::Flow(error) => error.is_retryable(&hook),
            Self::Hook(error) => hook(error),
            Self::Store(_) | Self::Driver(_) | Self::Tokens(_) | Self::Cooldowns(_) => false,
        }
    }
}
