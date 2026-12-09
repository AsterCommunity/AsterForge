//! The account flows that mail a link (feature `flows`): a password reset and the
//! activation mail asked for again, answered at once and delivered by a worker.
//!
//! - **The request path does no database work.** [`AccountFlows::request_password_reset`] and
//!   [`AccountFlows::request_activation`] parse the address or identifier, queue the request and
//!   return, the same for every address, known or not; they are not `async`. Answer every
//!   accepted request alike ("if the account exists, a mail is on its way").
//! - **The worker decides, in one transaction per request.** [`DeferredMailWorker::run`] looks
//!   the account up, locks it, checks its state, asks the product ([`AccountHooks`]) for its
//!   profile and admission, takes the flow's allowance (a new link or the live one again, as
//!   `VerificationTokenStore::plan_link_in` says), and writes the mail to the outbox and the
//!   entry to the audit log, both composed by the product: all of it, or none, within
//!   the policy's [`DeliveryDeadline`].
//! - **What can be lost, and what that costs.** A request refused because the queue was full
//!   (answered as accepted), one dropped after three retries, another error or the deadline,
//!   and those waiting when the process is killed: none of them wrote anything or took any allowance, and the user
//!   asks again.
//!
//! | State of the account | Password reset | Activation mail |
//! |---|---|---|
//! | none, deleted, or no longer named so | nothing | nothing |
//! | awaiting activation | mailed | mailed |
//! | unchecked, assumed, proven | mailed | nothing |
//! | awaiting a claim, or disabled | nothing | nothing |
//! | no profile, not admitted, allowance used up | nothing | nothing |
//! | password sign-in off | refused at once ([`RequestRefused::Disabled`]) | as above |
//!
//! ```ignore
//! let stores = FlowStores::connect(
//!     &ready,
//!     TokenKeys::derive(&master_key),
//!     CooldownKey::derive(&master_key),
//!     runtime_id, // the process's, as the outbox dispatcher's
//! )?;
//! let (flows, worker) = AccountFlows::new(stores, hooks, policy);
//! tokio::spawn(worker.run(shutdown_signal()));
//! // In the handler of POST /password/reset/request:
//! match flows.request_password_reset(&body.email, request_info) {
//!     Ok(()) => answer_accepted(),                      // the same for every address
//!     Err(RequestRefused::Disabled) => answer_password_sign_in_off(),
//!     Err(RequestRefused::Malformed) => answer_malformed(),
//!     Err(RequestRefused::WorkerStopped) => answer_unavailable(),
//! }
//! ```

use std::sync::{Arc, RwLock};

use aster_forge_audit::AuditLogStore;
use aster_forge_db::schema::{ForgeReady, ForgeStore as _, StoreNotReady};
use aster_forge_mail::MailOutboxStore;
use aster_forge_utils::id::RuntimeId;
use aster_forge_validation::email::NormalizedEmail;
use aster_forge_validation::identity::login::LoginIdentifier;
use sea_orm::DatabaseConnection;

use crate::accounts::AccountStore;
use crate::verification::{CooldownKey, CooldownStore, TokenKeys, VerificationTokenStore};

mod deliver;
mod error;
mod hooks;
mod policy;
mod queue;
mod worker;

pub use crate::shared::setting::{DeliveryDeadline, DeliveryDeadlineBounds};
pub use error::RequestRefused;
pub use hooks::{AccountHooks, LinkAudit, LinkMail, MailFlow};
pub use policy::{
    ACTIVATION, DEFAULT_DELIVERY_DEADLINE, FlowPolicy, MailPolicy, PASSWORD_RESET, PasswordSignIn,
};
pub use queue::DEFERRED_QUEUE_CAPACITY;
pub use worker::DeferredMailWorker;

use queue::{Pushed, Queue, Request};

/// The stores the flows write, connected from one `ForgeReady`, so the flows' transactions and
/// every store are on the one database: the accounts, the links, the allowances, and the mail
/// outbox and the audit log the deliveries write.
#[derive(Clone, Debug)]
pub struct FlowStores {
    accounts: AccountStore,
    tokens: VerificationTokenStore,
    cooldowns: CooldownStore,
    outbox: MailOutboxStore,
    audit: AuditLogStore,
}

impl FlowStores {
    /// The account, link, allowance, mail outbox and audit stores of `ready`, with the link keys
    /// and the allowance key ([`TokenKeys::derive`] and [`CooldownKey::derive`] from the master
    /// key, say) and the process's runtime id (the outbox store's; the flows only insert rows).
    ///
    /// # Errors
    ///
    /// [`StoreNotReady`] when `ready` lacks a store's tables: extend the account, verification,
    /// mail and audit migration sets.
    pub fn connect(
        ready: &ForgeReady,
        token_keys: TokenKeys,
        cooldown_key: CooldownKey,
        instance: RuntimeId,
    ) -> Result<Self, StoreNotReady> {
        Ok(Self {
            accounts: AccountStore::connect(ready)?,
            tokens: VerificationTokenStore::connect_with(ready, token_keys)?,
            cooldowns: CooldownStore::connect_with(ready, cooldown_key)?,
            outbox: MailOutboxStore::connect_with(ready, instance)?,
            audit: AuditLogStore::connect(ready)?,
        })
    }
}

/// What the request path and the worker share.
pub(crate) struct Inner<H: AccountHooks> {
    accounts: AccountStore,
    tokens: VerificationTokenStore,
    cooldowns: CooldownStore,
    outbox: MailOutboxStore,
    audit: AuditLogStore,
    hooks: H,
    policy: RwLock<Arc<FlowPolicy>>,
    queue: Queue<H::Context>,
}

impl<H: AccountHooks> Inner<H> {
    /// The database of every store.
    const fn db(&self) -> &DatabaseConnection {
        self.accounts.connection()
    }

    /// The policy as it is now.
    fn policy(&self) -> Arc<FlowPolicy> {
        Arc::clone(
            &self
                .policy
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }
}

/// The account flows that mail a link. Cheap to clone; every clone queues for the one worker.
pub struct AccountFlows<H: AccountHooks> {
    inner: Arc<Inner<H>>,
}

impl<H: AccountHooks> Clone for AccountFlows<H> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<H: AccountHooks> std::fmt::Debug for AccountFlows<H> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AccountFlows")
            .finish_non_exhaustive()
    }
}

impl<H: AccountHooks> AccountFlows<H> {
    /// The flows over `stores` and their worker, which the product spawns at once
    /// ([`DeferredMailWorker::run`]); requests are refused until it runs.
    pub fn new(stores: FlowStores, hooks: H, policy: FlowPolicy) -> (Self, DeferredMailWorker<H>) {
        let inner = Arc::new(Inner {
            accounts: stores.accounts,
            tokens: stores.tokens,
            cooldowns: stores.cooldowns,
            outbox: stores.outbox,
            audit: stores.audit,
            hooks,
            policy: RwLock::new(Arc::new(policy)),
            queue: Queue::new(),
        });
        (
            Self {
                inner: Arc::clone(&inner),
            },
            DeferredMailWorker { inner },
        )
    }

    /// Replaces the policy (a configuration reload). Requests queued before are delivered under
    /// the new one: a reset queued before password sign-in was switched off is dropped.
    pub fn set_policy(&self, policy: FlowPolicy) {
        *self
            .inner
            .policy
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::new(policy);
    }

    /// Queues a password reset for `email`: the worker mails a link to the account with that
    /// address, if there is one that may have it. No database work, no `await`.
    ///
    /// # Errors
    ///
    /// [`RequestRefused::Disabled`] when password sign-in is off, before the address is read;
    /// [`RequestRefused::Malformed`] for an address that does not parse;
    /// [`RequestRefused::WorkerStopped`] when no worker runs.
    pub fn request_password_reset(
        &self,
        email: &str,
        context: H::Context,
    ) -> Result<(), RequestRefused> {
        if !self.inner.policy().takes(MailFlow::PasswordReset) {
            return Err(RequestRefused::Disabled);
        }
        let email = NormalizedEmail::parse(email).map_err(|_| RequestRefused::Malformed)?;
        self.queue(
            MailFlow::PasswordReset,
            LoginIdentifier::Email(email),
            context,
        )
    }

    /// Queues the activation mail again for `identifier` (a username or an address, under the
    /// policy's username rules): the worker mails the activation link to the account it names,
    /// if that account awaits activation. No database work, no `await`.
    ///
    /// # Errors
    ///
    /// As [`Self::request_password_reset`].
    pub fn request_activation(
        &self,
        identifier: &str,
        context: H::Context,
    ) -> Result<(), RequestRefused> {
        let identifier = LoginIdentifier::parse(identifier, self.inner.policy().usernames())
            .map_err(|_| RequestRefused::Malformed)?;
        self.queue(MailFlow::Activation, identifier, context)
    }

    fn queue(
        &self,
        flow: MailFlow,
        identifier: LoginIdentifier,
        context: H::Context,
    ) -> Result<(), RequestRefused> {
        let key = match &identifier {
            LoginIdentifier::Email(email) => email.as_str().to_owned(),
            LoginIdentifier::Username(username) => username.as_str().to_owned(),
        };
        let pushed = self.inner.queue.push(Request {
            flow,
            key,
            identifier,
            context,
        });
        match pushed {
            Err(stopped) => {
                if stopped.first {
                    aster_forge_logging::error!(
                        flow = flow.as_str(),
                        "account flow requests refused: the deferred mail worker is not running"
                    );
                }
                Err(RequestRefused::WorkerStopped)
            }
            Ok(Pushed::Full { first: true }) => {
                aster_forge_logging::warn!(
                    flow = flow.as_str(),
                    capacity = DEFERRED_QUEUE_CAPACITY,
                    "account flow queue full: requests are answered but dropped"
                );
                Ok(())
            }
            Ok(pushed) => {
                aster_forge_logging::debug!(
                    flow = flow.as_str(),
                    queued = pushed.as_str(),
                    "account flow request queued"
                );
                Ok(())
            }
        }
    }
}
