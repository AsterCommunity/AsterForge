//! What the product does inside a flow's transaction: [`AccountHooks`].

use std::future::Future;

use chrono::{DateTime, Utc};

use crate::AuthTxn;
use crate::account::stage::{Account as AccountStage, Token};
use crate::accounts::Account;
use crate::verification::LinkSecret;

/// The flow a deferred request runs.
/// Exhaustive on purpose: a product's `send_mail_in` and `record_in` match every flow, so a new
/// one is a compile error there rather than a wrong template.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MailFlow {
    /// A password reset link, to the account's address.
    PasswordReset,
    /// The activation link of an account awaiting activation: at registration, or asked for
    /// again.
    Activation,
    /// A notice to the owner of an address someone tried to register with ("sign in, or reset
    /// the password"): no link.
    AddressTaken,
}

impl MailFlow {
    /// A stable `snake_case` name for logs and metrics labels.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PasswordReset => "password_reset",
            Self::Activation => "activation",
            Self::AddressTaken => "address_taken",
        }
    }
}

/// A mail for [`AccountHooks::send_mail_in`]. Exhaustive, as [`MailFlow`] is.
#[derive(Debug)]
pub enum FlowMail<'a> {
    /// A link to the account's address: a password reset or an activation.
    Link(LinkMail<'a>),
    /// A notice to the owner of an address someone tried to register with.
    AddressTaken(&'a Account),
}

/// What [`AccountHooks::record_in`] writes to the audit. Exhaustive, as [`MailFlow`] is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccountEvent {
    /// A password reset link was mailed.
    ResetMailed,
    /// An activation link was mailed.
    ActivationMailed,
    /// The owner of an address was told someone tried to register with it.
    AddressTakenNoticed,
    /// An account awaiting activation was activated: its address is proven.
    Activated,
    /// An activation link was tried with a wrong password (bounded by the sign-in backoff).
    ActivationFailed,
    /// A live activation link was refused (the account is no longer awaiting activation, is
    /// disabled, has another address now, or the product does not admit it).
    ActivationRefused,
}

impl AccountEvent {
    /// A stable `snake_case` name for logs and metrics labels.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ResetMailed => "reset_mailed",
            Self::ActivationMailed => "activation_mailed",
            Self::AddressTakenNoticed => "address_taken_noticed",
            Self::Activated => "activated",
            Self::ActivationFailed => "activation_failed",
            Self::ActivationRefused => "activation_refused",
        }
    }

    /// The event of a mail of `flow`.
    pub(super) const fn mailed(flow: MailFlow) -> Self {
        match flow {
            MailFlow::PasswordReset => Self::ResetMailed,
            MailFlow::Activation => Self::ActivationMailed,
            MailFlow::AddressTaken => Self::AddressTakenNoticed,
        }
    }
}

/// A link mail for [`AccountHooks::send_mail_in`]: the product renders its template and queues
/// it, in the transaction. `Debug` hides the link.
pub struct LinkMail<'a> {
    pub(super) flow: MailFlow,
    pub(super) account: &'a Account,
    pub(super) link: &'a LinkSecret,
    pub(super) expires_at: DateTime<Utc>,
    pub(super) repeat: bool,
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

    /// Whether the live link is mailed again (`true`) or a new one (`false`). The same link may
    /// be mailed several times: give every mail an idempotency key of its own.
    #[must_use]
    pub const fn is_repeat(&self) -> bool {
        self.repeat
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

/// The product's part of the account flows, all inside the flow's transaction: its profile row,
/// its admission rules, its mail and its audit. No method has a default body; an error rolls the
/// whole transaction back.
///
/// The methods run under the account's lock, in this order: [`Self::lock_profile_in`] and
/// [`Self::admits_in`] at the `Account` stage, then (after the allowance and the link)
/// [`Self::send_mail_in`] and [`Self::record_in`] at the `Token` stage. A refusal is recorded
/// too ([`AccountEvent::ActivationRefused`]). The removal of an account that never activated
/// asks [`Self::remove_unactivated_in`] at the `Account` stage.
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
    /// its own status): `false` mails nothing. The taken-address notice is asked for every live
    /// account, whatever its standing or status (its owner should know): this decides alone
    /// whether it goes.
    fn admits_in(
        &self,
        txn: &AuthTxn<'_, AccountStage>,
        account: &Account,
        profile: &Self::Profile,
        flow: MailFlow,
    ) -> impl Future<Output = Result<bool, Self::Error>> + Send;

    /// Queues `mail` in the product's outbox, in the transaction, so it is sent only if the
    /// transaction commits.
    fn send_mail_in(
        &self,
        txn: &AuthTxn<'_, Token>,
        mail: FlowMail<'_>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Writes the audit row of `event`, in the transaction.
    fn record_in(
        &self,
        txn: &AuthTxn<'_, Token>,
        account: &Account,
        event: AccountEvent,
        context: &Self::Context,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Removes the product's rows of an account that never activated, before Forge deletes the
    /// account in the same transaction ([`AccountFlows::delete_unactivated`](super::AccountFlows::delete_unactivated)),
    /// at the `Account` stage. Delete, or detach, every row keyed to the account (keys into the
    /// account table are `RESTRICT`): its profile row, and the audit rows
    /// [`Self::record_in`] wrote for it; write nothing new. `false` keeps the account (something
    /// was granted to it): the transaction rolls back, whatever the hook wrote. A kept account
    /// stays awaiting activation for good: its window has ended, so no activation link is mailed
    /// or accepted any more; an administrator activates or deletes it.
    fn remove_unactivated_in(
        &self,
        txn: &AuthTxn<'_, AccountStage>,
        account: &Account,
    ) -> impl Future<Output = Result<bool, Self::Error>> + Send;

    /// Whether running the whole transaction again may cure `error` (a deadlock in the product's
    /// statements, say). Three retries at most.
    fn is_retryable(&self, error: &Self::Error) -> bool;
}
