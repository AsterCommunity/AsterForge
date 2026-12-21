//! What can end a deferred request: [`FlowError`], and the answers of the request path.

use aster_forge_audit::AuditLogStoreError;
use aster_forge_db::DbError;
use aster_forge_db::lock::StampError;
use aster_forge_mail::MailOutboxStoreError;
use aster_forge_tasks::TaskStoreError;
use aster_forge_utils::idempotency_key::IdempotencyKeyError;

use crate::accounts::AccountStoreError;
use crate::credentials::PasswordWorkError;
use crate::verification::{CooldownStoreError, VerificationStoreError};

/// Why a request was not queued. Answer [`Self::Disabled`] as the instance's public policy,
/// [`Self::Malformed`] as any malformed input, and [`Self::WorkerStopped`] and [`Self::Full`]
/// as a service failure (503) for everyone alike.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum RequestRefused {
    /// The policy does not take this flow (password sign-in is off, so there is no reset and no
    /// activation): the same answer for every input, without parsing it. Nothing was queued.
    #[error("the flow is switched off")]
    Disabled,
    /// The address or identifier does not parse; nothing was queued.
    #[error("the request is malformed")]
    Malformed,
    /// No public site origin is configured, so no link can be mailed (a fresh install, before
    /// its setup writes one). Answer it as the product's "public site URL required". Nothing was
    /// queued.
    #[error("no public site origin is configured")]
    NoPublicOrigin,
    /// No [`super::DeferredMailWorker`] runs: the product never started it, or it ended (it is
    /// draining for a shutdown, say). Nothing was queued.
    #[error("the deferred mail worker is not running")]
    WorkerStopped,
    /// The deferred queue is full: [`super::DEFERRED_QUEUE_CAPACITY`] requests already wait and
    /// the worker has not taken one yet. Nothing was queued; the user asks again.
    #[error("the deferred mail queue is full")]
    Full,
}

/// No public site origin is configured: the request is refused
/// ([`RequestRefused::NoPublicOrigin`], [`FlowError::NoPublicOrigin`]) before it writes anything.
#[derive(Debug)]
pub(crate) struct NoOrigin;

impl From<NoOrigin> for RequestRefused {
    fn from(NoOrigin: NoOrigin) -> Self {
        Self::NoPublicOrigin
    }
}

impl<E> From<NoOrigin> for FlowError<E> {
    fn from(NoOrigin: NoOrigin) -> Self {
        Self::NoPublicOrigin
    }
}

/// Why a flow call failed: a store, the product's hook, password work, or the policy. Nothing of
/// the call was written (its transaction rolled back), and nothing was charged to an allowance.
/// The worker logs it for a deferred request (never the address) and drops the request.
///
/// Which variants each call returns:
///
/// | Call | Variants |
/// |---|---|
/// | `register_in` | `Disabled`, `NoPublicOrigin`, `Accounts`, `LifecycleMismatch` |
/// | `create_account_in` | `Disabled`, `Accounts`, `Audit`, `DeliveryKey`, `KeyTaken`, `Hook` |
/// | `confirm_activation` | `Accounts`, `Tokens`, `Cooldowns`, `Audit`, `DeliveryKey`, `KeyTaken`, `Database`, `PasswordWork`, `Hook` |
/// | `delete_unactivated` | `Accounts`, `Tokens`, `Cooldowns`, `Database`, `Hook` |
/// | a deferred request (logged) | `Accounts`, `Tokens`, `Cooldowns`, `Outbox`, `Audit`, `DeliveryKey`, `KeyTaken`, `Database`, `Hook` |
/// | `delete_account_in` | `Accounts`, `Mfa` (feature `mfa`), `Tokens`, `Cooldowns`, `Audit`, `DeliveryKey`, `KeyTaken`, `Tasks`, `Hook`, `LifecycleMismatch` |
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
    /// The mail outbox store failed.
    #[error("the mail outbox store failed")]
    Outbox(#[from] MailOutboxStoreError),
    /// The audit log store failed.
    #[error("the audit log store failed")]
    Audit(#[from] AuditLogStoreError),
    /// The task queue failed: queuing a deletion's account purge.
    #[error("the task queue failed")]
    Tasks(#[from] TaskStoreError),
    /// The fresh idempotency key of a mail or an audit row was refused.
    #[error("the delivery's idempotency key was refused")]
    DeliveryKey(#[from] IdempotencyKeyError),
    /// The own fresh key of a mail or an audit row was already in the outbox or the audit log.
    #[error("the delivery's idempotency key is already taken")]
    KeyTaken,
    /// Beginning or committing the transaction failed, or it passed its deadline
    /// (`DbError::PastDeadline`).
    #[error("the transaction failed")]
    Database(#[from] DbError),
    /// The password could not be verified (the hash workers are closed or failed).
    #[error("password verification failed")]
    PasswordWork(#[from] PasswordWorkError),
    /// An administrative batch names one kind of change twice, or disables the account together
    /// with a temporary password: nothing was asked or written. A product bug.
    #[error("the administrative changes conflict")]
    ConflictingChanges,
    /// An administrator's new address was taken by another account between the batch's check and
    /// its write (a concurrent registration or change): the transaction rolls back. Ask again.
    #[error("the new address was taken meanwhile")]
    AddressTakenMeanwhile,
    /// The invitation an acceptance found pending was revoked, accepted or expired before its
    /// lock (`AccountFlows::accept_invitation_in`): the account was created by then, so return
    /// the error and the transaction rolls back. Answer "invitation not valid".
    #[cfg(feature = "invitations")]
    #[error("the invitation ended meanwhile")]
    InvitationEndedMeanwhile,
    /// The MFA store failed (an administrator removing the second factors).
    #[cfg(feature = "mfa")]
    #[error("the MFA store failed")]
    Mfa(#[from] crate::mfa::MfaStoreError),
    /// A product hook failed.
    #[error("a product hook failed")]
    Hook(#[source] E),
    /// A decision of the account lifecycle the flow can't carry out: a fact it doesn't learn, an
    /// audit where it has no product context, an end it doesn't take. A bug in Forge: nothing
    /// is written (the transaction rolls back).
    #[error("the account lifecycle decided something this flow can't carry out")]
    LifecycleMismatch,
    /// The policy does not take the flow: registering, or an administrator's creation of an
    /// account (`create_account_in`), while password sign-in is off. The product offers no local
    /// registration or creation then.
    #[error("the flow is switched off")]
    Disabled,
    /// A call that mails a link (a registration awaiting activation, an email change, an
    /// invitation, the external mail step) while no public site origin is configured. Answer it
    /// as the product's "public site URL required". Nothing was written.
    #[error("no public site origin is configured")]
    NoPublicOrigin,
}

impl<E> FlowError<E> {
    /// Whether running the transaction again may succeed: a retryable database error, or a hook
    /// error `hook` (the hooks' judgement) calls retryable. For a retrying boundary that runs
    /// account flows inside a larger transaction (the external flows).
    pub fn is_retryable(&self, hook: impl FnOnce(&E) -> bool) -> bool {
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
            | Self::Tasks(TaskStoreError::Database(error))
            | Self::Database(error) => error.is_retryable(),
            Self::Tokens(_)
            | Self::Cooldowns(_)
            | Self::Outbox(_)
            | Self::Audit(_)
            | Self::Tasks(_)
            | Self::DeliveryKey(_)
            | Self::KeyTaken
            | Self::PasswordWork(_)
            | Self::Disabled
            | Self::NoPublicOrigin
            | Self::ConflictingChanges
            | Self::AddressTakenMeanwhile
            | Self::LifecycleMismatch => false,
            #[cfg(feature = "invitations")]
            Self::InvitationEndedMeanwhile => false,
            #[cfg(feature = "mfa")]
            Self::Mfa(crate::mfa::MfaStoreError::Database(error)) => error.is_retryable(),
            #[cfg(feature = "mfa")]
            Self::Mfa(_) => false,
            Self::Hook(error) => hook(error),
        }
    }
}
