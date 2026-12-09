//! What can end a deferred request: [`FlowError`], and the answers of the request path.

use aster_forge_db::DbError;

use crate::accounts::AccountStoreError;
use crate::credentials::PasswordWorkError;
use crate::verification::{CooldownStoreError, VerificationStoreError};

/// Why a request was not queued. Answer [`Self::Disabled`] as the instance's public policy,
/// [`Self::Malformed`] as any malformed input, and [`Self::WorkerStopped`] as a service failure
/// (503) for everyone alike.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum RequestRefused {
    /// The policy does not take this flow (password sign-in is off, so there is no reset and no
    /// activation): the same answer for every input, without parsing it. Nothing was queued.
    #[error("the flow is switched off")]
    Disabled,
    /// The address or identifier does not parse; nothing was queued.
    #[error("the request is malformed")]
    Malformed,
    /// No [`super::DeferredMailWorker`] runs: the product never started it, or it ended (it is
    /// draining for a shutdown, say). Nothing was queued.
    #[error("the deferred mail worker is not running")]
    WorkerStopped,
}

/// Why a flow call failed: a store, the product's hook, password work, or the policy. Nothing of
/// the call was written (its transaction rolled back), and nothing was charged to an allowance.
/// The worker logs it for a deferred request (never the address) and drops the request.
///
/// Which variants each call returns:
///
/// | Call | Variants |
/// |---|---|
/// | `activation_mail` | `Disabled`, `NotAwaitingActivation` |
/// | `hold_taken_address_in` | `Disabled`, `Accounts` |
/// | `confirm_activation` | `Accounts`, `Tokens`, `Cooldowns`, `Database`, `PasswordWork`, `Hook` |
/// | a deferred request (logged) | `Accounts`, `Tokens`, `Cooldowns`, `Database`, `Hook` |
#[derive(Debug, thiserror::Error)]
pub enum FlowError<E> {
    /// The account store failed.
    #[error("the account store failed")]
    Accounts(#[from] AccountStoreError),
    /// The verification token store failed.
    #[error("the verification token store failed")]
    Tokens(#[from] VerificationStoreError),
    /// The allowance store failed.
    #[error("the cooldown store failed")]
    Cooldowns(#[from] CooldownStoreError),
    /// Beginning or committing the transaction failed.
    #[error("the transaction failed")]
    Database(#[from] DbError),
    /// The password could not be verified (the hash workers are closed or failed).
    #[error("password verification failed")]
    PasswordWork(#[from] PasswordWorkError),
    /// A product hook failed.
    #[error("a product hook failed")]
    Hook(#[source] E),
    /// The policy does not take the flow: registering with an activation mail while password
    /// sign-in is off. The product offers no local registration then.
    #[error("the flow is switched off")]
    Disabled,
    /// The new account given to `AccountFlows::activation_mail` does not await activation (it was
    /// created otherwise, activation off): nothing to mail.
    #[error("the account does not await activation")]
    NotAwaitingActivation,
}

impl<E> FlowError<E> {
    /// Whether running the transaction again may succeed: a retryable database error, or a hook
    /// error the hooks call retryable.
    pub(super) fn is_retryable(&self, hook: impl FnOnce(&E) -> bool) -> bool {
        match self {
            Self::Accounts(error) => error.is_retryable(),
            Self::Tokens(VerificationStoreError::Database(error))
            | Self::Cooldowns(CooldownStoreError::Database(error))
            | Self::Database(error) => error.is_retryable(),
            Self::Tokens(_)
            | Self::Cooldowns(_)
            | Self::PasswordWork(_)
            | Self::Disabled
            | Self::NotAwaitingActivation => false,
            Self::Hook(error) => hook(error),
        }
    }
}
