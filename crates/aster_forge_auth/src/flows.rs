//! The account flows that mail a link (feature `account-flows`): a password reset and the
//! activation mail asked for again, answered at once and delivered by a worker.
//!
//! - **The request path does no database work.** [`AccountFlows::request_password_reset`] and
//!   [`AccountFlows::request_activation`] parse the address or identifier, queue the request and
//!   return, the same for every address, known or not; they are not `async`. Answer every
//!   accepted request alike ("if the account exists, a mail is on its way").
//! - **The worker decides, in one transaction per request.** [`DeferredMailWorker::run`] looks
//!   the account up, locks it, checks its state, asks the product ([`AccountHooks`]) for its
//!   profile and admission, takes the flow's allowance (a new link or the live one again, as
//!   `VerificationTokenStore::plan_link_in` says), mails the link and records it: all of it, or
//!   none.
//! - **What can be lost, and what that costs.** A request refused because the queue was full
//!   (answered as accepted), one dropped after three retries or another error, and those waiting
//!   when the process is killed: none of them wrote anything or took any allowance, and the user
//!   asks again.
//!
//! | State of the account | Password reset | Activation mail |
//! |---|---|---|
//! | none, deleted, or no longer named so | nothing | nothing |
//! | awaiting activation | mailed | mailed |
//! | unchecked, assumed, proven | mailed | nothing |
//! | awaiting a claim, or disabled | nothing | nothing |
//! | no profile, not admitted, allowance used up | nothing | nothing |
//!
//! ```ignore
//! let (flows, worker) = AccountFlows::new(db.clone(), FlowStores { accounts, tokens, cooldowns }, hooks, policy);
//! tokio::spawn(worker.run(shutdown_signal()));
//! // In the handler of POST /password/reset/request:
//! match flows.request_password_reset(&body.email, request_info) {
//!     Ok(()) => answer_accepted(),                      // the same for every address
//!     Err(RequestRefused::Malformed) => answer_malformed(),
//!     Err(RequestRefused::WorkerStopped) => answer_unavailable(),
//! }
//! ```

use std::sync::Arc;

use aster_forge_validation::email::NormalizedEmail;
use aster_forge_validation::login::LoginIdentifier;
use sea_orm::DatabaseConnection;

use crate::accounts::AccountStore;
use crate::verification::{CooldownStore, VerificationTokenStore};

mod deliver;
mod error;
mod hooks;
mod policy;
mod queue;
mod worker;

pub use error::RequestRefused;
pub use hooks::{AccountHooks, LinkMail, MailFlow};
pub use policy::{ACTIVATION, FlowPolicy, MailPolicy, PASSWORD_RESET};
pub use queue::DEFERRED_QUEUE_CAPACITY;
pub use worker::DeferredMailWorker;

use queue::{Pushed, Queue, Request};

/// The stores the flows write: all connected from the same `ForgeReady`.
#[derive(Clone, Debug)]
pub struct FlowStores {
    /// The accounts.
    pub accounts: AccountStore,
    /// The links.
    pub tokens: VerificationTokenStore,
    /// The allowances.
    pub cooldowns: CooldownStore,
}

/// What the request path and the worker share.
pub(crate) struct Inner<H: AccountHooks> {
    db: DatabaseConnection,
    accounts: AccountStore,
    tokens: VerificationTokenStore,
    cooldowns: CooldownStore,
    hooks: H,
    policy: FlowPolicy,
    queue: Queue<H::Context>,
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
    /// The flows over `db` (the database the stores were connected to) and their worker, which
    /// the product runs ([`DeferredMailWorker::run`]); requests are refused until it does.
    #[must_use]
    pub fn new(
        db: DatabaseConnection,
        stores: FlowStores,
        hooks: H,
        policy: FlowPolicy,
    ) -> (Self, DeferredMailWorker<H>) {
        let inner = Arc::new(Inner {
            db,
            accounts: stores.accounts,
            tokens: stores.tokens,
            cooldowns: stores.cooldowns,
            hooks,
            policy,
            queue: Queue::new(),
        });
        (
            Self {
                inner: Arc::clone(&inner),
            },
            DeferredMailWorker { inner },
        )
    }

    /// Queues a password reset for `email`: the worker mails a link to the account with that
    /// address, if there is one that may have it. No database work, no `await`.
    ///
    /// # Errors
    ///
    /// [`RequestRefused::Malformed`] for an address that does not parse;
    /// [`RequestRefused::WorkerStopped`] when no worker runs.
    pub fn request_password_reset(
        &self,
        email: &str,
        context: H::Context,
    ) -> Result<(), RequestRefused> {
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
        let identifier = LoginIdentifier::parse(identifier, self.inner.policy.usernames())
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
            Err(refused) => {
                aster_forge_logging::error!(
                    flow = flow.as_str(),
                    "account flow request refused: the deferred mail worker is not running"
                );
                Err(refused)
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
