//! What the product does inside a flow's transaction: [`AccountHooks`].

use std::future::Future;

use aster_forge_audit::AuditLogCreate;
use aster_forge_mail::MailOutboxCreate;
use aster_forge_utils::idempotency_key::IdempotencyKey;
use chrono::{DateTime, Utc};

use crate::AuthTxn;
use crate::accounts::Account;
use crate::stage::Account as AccountStage;
use crate::verification::LinkSecret;

/// The flow a deferred request runs.
/// Exhaustive on purpose: a product's `link_mail` and `link_audit` match every flow, so a new one
/// is a compile error there rather than a wrong template.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MailFlow {
    /// A password reset link, to the account's address.
    PasswordReset,
    /// The activation link of an account awaiting activation, mailed again.
    Activation,
}

impl MailFlow {
    /// A stable `snake_case` name for logs and metrics labels.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PasswordReset => "password_reset",
            Self::Activation => "activation",
        }
    }
}

/// A link mail for [`AccountHooks::link_mail`] to compose into the product's outbox row.
/// `Debug` hides the link.
pub struct LinkMail<'a> {
    pub(super) flow: MailFlow,
    pub(super) account: &'a Account,
    pub(super) link: &'a LinkSecret,
    pub(super) expires_at: DateTime<Utc>,
    pub(super) repeat: bool,
    pub(super) key: &'a IdempotencyKey,
}

impl LinkMail<'_> {
    /// Which flow's mail.
    #[must_use]
    pub const fn flow(&self) -> MailFlow {
        self.flow
    }

    /// The account, as read under its lock; mail it to [`Account::email`].
    #[must_use]
    pub const fn account(&self) -> &Account {
        self.account
    }

    /// The secret for the link's URL.
    #[must_use]
    pub const fn link(&self) -> &LinkSecret {
        self.link
    }

    /// When the link stops working, for the mail to name.
    #[must_use]
    pub const fn expires_at(&self) -> DateTime<Utc> {
        self.expires_at
    }

    /// Whether the live link is mailed again (`true`) or a new one (`false`).
    #[must_use]
    pub const fn is_repeat(&self) -> bool {
        self.repeat
    }

    /// The outbox row's idempotency key: this delivery's own, so a link mailed again is a mail
    /// of its own. Use it as [`MailOutboxCreate::idempotency_key`]; Forge sets it there anyway.
    #[must_use]
    pub const fn idempotency_key(&self) -> &IdempotencyKey {
        self.key
    }
}

/// The audit entry of a mailed link, for [`AccountHooks::link_audit`] to compose.
#[derive(Debug)]
pub struct LinkAudit<'a> {
    pub(super) flow: MailFlow,
    pub(super) account: &'a Account,
    pub(super) repeat: bool,
    pub(super) key: &'a IdempotencyKey,
}

impl LinkAudit<'_> {
    /// Which flow's link was mailed.
    #[must_use]
    pub const fn flow(&self) -> MailFlow {
        self.flow
    }

    /// The account, as read under its lock.
    #[must_use]
    pub const fn account(&self) -> &Account {
        self.account
    }

    /// Whether the live link was mailed again (`true`) or a new one (`false`).
    #[must_use]
    pub const fn is_repeat(&self) -> bool {
        self.repeat
    }

    /// The audit row's idempotency key: this delivery's own. Use it as
    /// [`AuditLogCreate::idempotency_key`]; Forge sets it there anyway.
    #[must_use]
    pub const fn idempotency_key(&self) -> &IdempotencyKey {
        self.key
    }
}

impl std::fmt::Debug for LinkMail<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LinkMail")
            .field("flow", &self.flow)
            .field("expires_at", &self.expires_at)
            .field("repeat", &self.repeat)
            .finish_non_exhaustive()
    }
}

/// The product's part of the account flows. No method has a default body; an error rolls the
/// whole delivery back.
///
/// Under the account's lock, in this order: [`Self::lock_profile_in`] and [`Self::admits_in`]
/// read the product's rows at the `Account` stage, in the transaction; then, after the allowance
/// and the link, [`Self::link_mail`] and [`Self::link_audit`] compose the outbox row and the
/// audit row (unless the product's audit scope declines it), which Forge writes in the same
/// transaction (`aster_forge_mail` and `aster_forge_audit`). The two compose hooks are synchronous and get no transaction: they cannot
/// wait on anything, so a mail is never sent from inside the delivery. The two reading hooks can;
/// keep them to the product's own rows: the whole delivery must end within
/// the policy's [`DeliveryDeadline`](super::DeliveryDeadline), or it is rolled back and dropped.
pub trait AccountHooks: Send + Sync + 'static {
    /// The product's error. [`Self::is_retryable`] tells which ones running the transaction
    /// again may cure.
    type Error: std::error::Error + Send + Sync + 'static;
    /// The product's profile row of an account, as locked by [`Self::lock_profile_in`].
    type Profile: Send + Sync;
    /// What a request carries to the audit (the client address, say).
    type Context: Clone + Send + Sync + 'static;

    /// Locks and reads the product's profile row of `account` (`FOR UPDATE`): `None` when there
    /// is none, and nothing is mailed.
    fn lock_profile_in(
        &self,
        txn: &AuthTxn<'_, AccountStage>,
        account: &Account,
    ) -> impl Future<Output = Result<Option<Self::Profile>, Self::Error>> + Send;

    /// Whether the product admits `flow` for this account and profile (its email policy, a ban,
    /// its own status): `false` mails nothing.
    fn admits_in(
        &self,
        txn: &AuthTxn<'_, AccountStage>,
        account: &Account,
        profile: &Self::Profile,
        flow: MailFlow,
    ) -> impl Future<Output = Result<bool, Self::Error>> + Send;

    /// The outbox row of `mail`: the product's template code and payload (the link's URL built
    /// from [`LinkMail::link`], its expiry) and recipient name. Forge inserts it in the delivery's
    /// transaction, so it is sent (by the outbox dispatcher, after the commit) only if the delivery
    /// commits. The key and the recipient are Forge's: it sets the row's `idempotency_key` to
    /// [`LinkMail::idempotency_key`] and its `to_address` to the account's address as read under
    /// its lock, whatever the product composed, so a link never goes to another address and a
    /// repeat is never taken for a mail already queued.
    ///
    /// # Errors
    ///
    /// The product's error, when it cannot compose the mail; the delivery rolls back.
    fn link_mail(
        &self,
        mail: &LinkMail<'_>,
        context: &Self::Context,
    ) -> Result<MailOutboxCreate, Self::Error>;

    /// The audit row of a mailed link, from the request's `context` (the client address, say).
    /// Forge inserts it in the delivery's transaction, keyed by [`LinkAudit::idempotency_key`]
    /// whatever the product composed.
    ///
    /// `None` when the product's audit scope declines the entry, read from its own configuration
    /// snapshot (audit off, or this action outside the recorded actions): Forge writes no audit row
    /// and still mails the link. That is the only reason to return `None`; an entry the product
    /// cannot compose is an error.
    ///
    /// # Errors
    ///
    /// The product's error, when it cannot compose the entry; the delivery rolls back.
    fn link_audit(
        &self,
        audit: &LinkAudit<'_>,
        context: &Self::Context,
    ) -> Result<Option<AuditLogCreate>, Self::Error>;

    /// Whether running the whole transaction again may cure `error` (a deadlock in the product's
    /// statements, say). Three retries at most.
    fn is_retryable(&self, error: &Self::Error) -> bool;
}
