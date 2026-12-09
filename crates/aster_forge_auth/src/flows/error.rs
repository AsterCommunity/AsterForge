//! What can end a deferred request: [`FlowError`], and the answers of the request path.

use aster_forge_audit::AuditLogStoreError;
use aster_forge_db::DbError;
use aster_forge_db::lock::StampError;
use aster_forge_mail::MailOutboxStoreError;
use aster_forge_utils::idempotency_key::IdempotencyKeyError;

use crate::accounts::AccountStoreError;
use crate::verification::{CooldownStoreError, VerificationStoreError};

/// Why a request was not queued. Answer [`Self::Disabled`] as the instance's public policy,
/// [`Self::Malformed`] as any malformed input, and [`Self::WorkerStopped`] as a service failure
/// (503) for everyone alike.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum RequestRefused {
    /// The policy does not take this flow (a password reset with password sign-in off): the
    /// same answer for every address, without parsing it. Nothing was queued.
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

/// What ended a deferred request's transaction. The worker logs it (never the address) and drops
/// the request: nothing of it was written, and nothing was charged to the allowance.
#[derive(Debug, thiserror::Error)]
pub(super) enum FlowError<E> {
    #[error("the account store failed")]
    Accounts(#[from] AccountStoreError),
    #[error("the verification token store failed")]
    Tokens(#[from] VerificationStoreError),
    #[error("the cooldown store failed")]
    Cooldowns(#[from] CooldownStoreError),
    #[error("the mail outbox store failed")]
    Outbox(#[from] MailOutboxStoreError),
    #[error("the audit log store failed")]
    Audit(#[from] AuditLogStoreError),
    #[error("the delivery's idempotency key was refused")]
    DeliveryKey(#[from] IdempotencyKeyError),
    /// The delivery's own fresh key was already in the outbox or the audit log.
    #[error("the delivery's idempotency key is already taken")]
    KeyTaken,
    #[error("the transaction failed")]
    Database(#[from] DbError),
    #[error("a product hook failed")]
    Hook(#[source] E),
}

impl<E> FlowError<E> {
    /// Whether running the transaction again may succeed: a retryable database error, or a hook
    /// error the hooks call retryable.
    pub(super) fn is_retryable(&self, hook: impl FnOnce(&E) -> bool) -> bool {
        match self {
            Self::Accounts(error) => error.is_retryable(),
            Self::Tokens(VerificationStoreError::Database(error))
            | Self::Cooldowns(CooldownStoreError::Database(error))
            | Self::Outbox(
                MailOutboxStoreError::Database(error)
                | MailOutboxStoreError::AfterInsert(StampError::Database(error)),
            )
            | Self::Audit(
                AuditLogStoreError::Database(error)
                | AuditLogStoreError::AfterInsert(StampError::Database(error)),
            )
            | Self::Database(error) => error.is_retryable(),
            Self::Tokens(_)
            | Self::Cooldowns(_)
            | Self::Outbox(_)
            | Self::Audit(_)
            | Self::DeliveryKey(_)
            | Self::KeyTaken => false,
            Self::Hook(error) => hook(error),
        }
    }
}
