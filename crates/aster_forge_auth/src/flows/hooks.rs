//! What the product does inside a flow's transaction: [`AccountHooks`].

use std::future::Future;

use aster_forge_audit::AuditLogCreate;
use aster_forge_mail::{MailOutboxCreate, MailSupersede};
use aster_forge_utils::idempotency_key::IdempotencyKey;
use aster_forge_validation::email::NormalizedEmail;
use chrono::{DateTime, Utc};

use super::admin::{AdminAction, AdminChange};
use crate::accounts::{Account, DeletedAccount};
use crate::stage::Account as AccountStage;
use crate::stage::Identity as IdentityStage;
use crate::verification::LinkSecret;

use super::steps::ClaimKind;
use crate::{AccountId, AccountPublicId, AuthTxn};

/// The flow a deferred request runs.
/// Exhaustive on purpose: a product's `flow_mail` and `flow_audit` match every flow and event, so
/// a new one is a compile error there rather than a wrong template.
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
    /// The link that confirms an email change, to the new address
    /// ([`AccountFlows::request_email_change`](super::AccountFlows::request_email_change)).
    EmailChange,
}

impl MailFlow {
    /// A stable `snake_case` name for logs and metrics labels.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PasswordReset => "password_reset",
            Self::Activation => "activation",
            Self::AddressTaken => "address_taken",
            Self::EmailChange => "email_change",
        }
    }
}

/// A mail for [`AccountHooks::flow_mail`] to compose into the product's outbox row. Exhaustive,
/// as [`MailFlow`] is.
#[derive(Debug)]
pub enum FlowMail<'a> {
    /// A link: a password reset or an activation to the account's address, an email change's to
    /// the new address ([`LinkMail::to`]).
    Link(LinkMail<'a>),
    /// A notice to the owner of an address someone tried to register with: no link.
    AddressTaken(NoticeMail<'a>),
    /// A notice that the account's password was reset, or set by an administrator ("if this
    /// wasn't you, …"): no link.
    PasswordChanged(NoticeMail<'a>),
    /// A notice that an administrator removed the account's second factors: no link.
    SecondFactorRemoved(NoticeMail<'a>),
    /// A notice to the owner of another address: someone tried to change an account's address
    /// to theirs ([`AddressNotice::to`]). No link; it names no account.
    AddressInUse(AddressNotice<'a>),
    /// A notice to the account's former address that its address changed
    /// ([`AddressNotice::to`]): by its owner's confirmation, or by an administrator. No link.
    EmailChanged(AddressNotice<'a>),
    /// A sign-in's email code, to the account's address
    /// ([`AccountFlows::send_email_code_in`](super::AccountFlows::send_email_code_in)).
    EmailCode(CodeMail<'a>),
    /// The link that confirms an address for a sign-in through an external provider, to that
    /// address (`aster_forge_external_auth`'s mail step): no account yet. It names the provider
    /// and the external account.
    ExternalMailStep(ExternalStepMail<'a>),
    /// A notice that an external provider's identity was linked to the account: a new way to sign
    /// in ("if this wasn't you, …"). No link.
    SignInMethodAdded(MethodNotice<'a>),
    /// A notice that the prepared account was claimed through an external provider (design
    /// §2.7). No link.
    AccountClaimed(MethodNotice<'a>),
}

impl FlowMail<'_> {
    /// Whom the mail goes to: the account's address, or the one a link or notice names. Forge
    /// sets [`MailOutboxCreate::to_address`] to it whatever the hook wrote.
    #[must_use]
    pub fn recipient(&self) -> &str {
        match self {
            Self::Link(mail) => mail.to,
            Self::AddressTaken(notice)
            | Self::PasswordChanged(notice)
            | Self::SecondFactorRemoved(notice) => notice.account.email(),
            Self::AddressInUse(notice) | Self::EmailChanged(notice) => notice.to,
            Self::EmailCode(mail) => mail.account.email(),
            Self::SignInMethodAdded(notice) | Self::AccountClaimed(notice) => {
                notice.account.email()
            }
            Self::ExternalMailStep(mail) => mail.to,
        }
    }

    /// The outbox row's idempotency key: this delivery's own, so a link mailed again is a mail
    /// of its own. Use it as [`MailOutboxCreate::idempotency_key`]; Forge sets it there anyway.
    #[must_use]
    pub const fn idempotency_key(&self) -> &IdempotencyKey {
        match self {
            Self::Link(mail) => mail.key,
            Self::AddressTaken(notice)
            | Self::PasswordChanged(notice)
            | Self::SecondFactorRemoved(notice) => notice.key,
            Self::AddressInUse(notice) | Self::EmailChanged(notice) => notice.key,
            Self::EmailCode(mail) => mail.key,
            Self::SignInMethodAdded(notice) | Self::AccountClaimed(notice) => notice.key,
            Self::ExternalMailStep(mail) => mail.key,
        }
    }

    /// Whether the mail replaces the unsent mails of its purpose to the account (#149), as Forge
    /// sets [`MailOutboxCreate::supersede`] whatever the hook wrote: a link or an address-taken
    /// notice mailed again makes the unsent one obsolete; a notice of a change reports its own
    /// change, so it replaces nothing.
    #[must_use]
    pub const fn supersede(&self) -> MailSupersede {
        match self {
            Self::Link(_)
            | Self::AddressTaken(_)
            | Self::AddressInUse(_)
            | Self::EmailCode(_)
            | Self::ExternalMailStep(_) => MailSupersede::Unsent,
            Self::PasswordChanged(_)
            | Self::SecondFactorRemoved(_)
            | Self::EmailChanged(_)
            | Self::SignInMethodAdded(_)
            | Self::AccountClaimed(_) => MailSupersede::Never,
        }
    }
}

/// A notice without a link, for [`FlowMail::AddressTaken`] and [`FlowMail::PasswordChanged`].
#[derive(Debug)]
pub struct NoticeMail<'a> {
    pub(super) account: &'a Account,
    pub(super) key: &'a IdempotencyKey,
}

impl NoticeMail<'_> {
    /// The account, as read under its lock: its address gets the notice.
    #[must_use]
    pub const fn account(&self) -> &Account {
        self.account
    }
}

/// A notice to an address other than the account's current one, for [`FlowMail::AddressInUse`]
/// and [`FlowMail::EmailChanged`].
#[derive(Debug)]
pub struct AddressNotice<'a> {
    pub(super) account: &'a Account,
    pub(super) to: &'a str,
    pub(super) key: &'a IdempotencyKey,
}

impl AddressNotice<'_> {
    /// The account, as read under its lock. An [`FlowMail::AddressInUse`] notice must not name
    /// it: it goes to someone else's address.
    #[must_use]
    pub const fn account(&self) -> &Account {
        self.account
    }

    /// The address the notice goes to.
    #[must_use]
    pub const fn to(&self) -> &str {
        self.to
    }
}

/// The external mail step's link, for [`FlowMail::ExternalMailStep`]. `Debug` hides the link and
/// the address.
pub struct ExternalStepMail<'a> {
    pub(super) to: &'a str,
    pub(super) link: &'a LinkSecret,
    pub(super) expires_at: DateTime<Utc>,
    pub(super) provider: &'a str,
    pub(super) external_account: &'a str,
    pub(super) pending: &'a str,
    pub(super) key: &'a IdempotencyKey,
}

impl ExternalStepMail<'_> {
    /// The pending sign-in's public id, for the link's URL beside [`Self::link`]: the page it
    /// opens continues that sign-in, in the browser that started it.
    #[must_use]
    pub const fn pending(&self) -> &str {
        self.pending
    }

    /// The address the link goes to, and confirms.
    #[must_use]
    pub const fn to(&self) -> &str {
        self.to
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

    /// The provider's name, as the product labels it.
    #[must_use]
    pub const fn provider(&self) -> &str {
        self.provider
    }

    /// The external account (its login, or its id).
    #[must_use]
    pub const fn external_account(&self) -> &str {
        self.external_account
    }
}

impl std::fmt::Debug for ExternalStepMail<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ExternalStepMail")
            .field("provider", &self.provider)
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

/// A notice of a new way to sign in, for [`FlowMail::SignInMethodAdded`].
#[derive(Debug)]
pub struct MethodNotice<'a> {
    pub(super) account: &'a Account,
    pub(super) provider: &'a str,
    pub(super) external_account: &'a str,
    pub(super) key: &'a IdempotencyKey,
}

impl MethodNotice<'_> {
    /// The account, as read under its lock: its address gets the notice.
    #[must_use]
    pub const fn account(&self) -> &Account {
        self.account
    }

    /// The provider's name, as the product labels it.
    #[must_use]
    pub const fn provider(&self) -> &str {
        self.provider
    }

    /// The external account (its login, or its id).
    #[must_use]
    pub const fn external_account(&self) -> &str {
        self.external_account
    }
}

/// A sign-in's email code, for [`FlowMail::EmailCode`]. `Debug` hides the code.
pub struct CodeMail<'a> {
    pub(super) account: &'a Account,
    pub(super) code: &'a str,
    pub(super) expires_at: DateTime<Utc>,
    pub(super) key: &'a IdempotencyKey,
}

impl CodeMail<'_> {
    /// The account, as read under its lock; the code goes to its address.
    #[must_use]
    pub const fn account(&self) -> &Account {
        self.account
    }

    /// The code's digits.
    #[must_use]
    pub const fn code(&self) -> &str {
        self.code
    }

    /// When the code stops working, for the mail to name.
    #[must_use]
    pub const fn expires_at(&self) -> DateTime<Utc> {
        self.expires_at
    }
}

impl std::fmt::Debug for CodeMail<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CodeMail")
            .field("account", &self.account.id())
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

/// What [`AccountHooks::flow_audit`] composes an audit entry of. Exhaustive, as [`MailFlow`] is.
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
    /// The password was reset by a mailed link: the address is proven, the session version
    /// moved, and the access review is due.
    PasswordReset,
    /// A reset removed what gave access without a sign-in (the account was unproven): the
    /// product's [`AccountHooks::remove_credentials_in`] ran. Written with
    /// [`Self::PasswordReset`].
    CredentialsRemoved,
    /// A reset link found live before the lock was refused under it (the account is disabled,
    /// awaiting a claim, has another address now, is past its registration window, has no
    /// profile, the product does not admit it, or password sign-in is off). The link is not
    /// checked again before the refusal: it may have been spent or expired meanwhile.
    ResetRefused,
    /// The account changed its own password in one of its sessions
    /// ([`AccountFlows::change_password`](super::AccountFlows::change_password)): every other
    /// session and the reset links ended. The owner acted: [`FlowAudit::actor`] is `None`, as for
    /// every event the owner causes, and the audit's account is who.
    PasswordChanged,
    /// An email change was asked for
    /// ([`AccountFlows::request_email_change`](super::AccountFlows::request_email_change)): the
    /// link went to the new address, or the notice to its owner, or nothing (that address's
    /// allowance used up). One event for all three, as the answer is.
    EmailChangeRequested,
    /// A pending email change was cancelled by its account.
    EmailChangeCancelled,
    /// The account's address changed by its owner's confirmation: the new address is proven.
    EmailChanged,
    /// An external provider created the account (`aster_forge_external_auth`'s flows), without a
    /// password: proven when the provider is authoritative for the address, else assumed.
    CreatedThroughProvider,
    /// A sign-in through a provider authoritative for the account's address, reporting it in this
    /// sign-in's claims, proved it.
    ProvenThroughProvider,
    /// An external provider's identity was linked to the account, on the link page after a recent
    /// sign-in (`aster_forge_external_auth`'s flows): a new way to sign in, noticed by mail.
    IdentityLinked,
    /// The prepared account was claimed through an external identity (design §2.7).
    Claimed,
    /// A sign-in's email code was mailed
    /// ([`AccountFlows::send_email_code_in`](super::AccountFlows::send_email_code_in)).
    EmailCodeSent,
    /// An email change's link was refused under the lock (the account has another address or
    /// change pending now, or the new address was taken meanwhile).
    EmailChangeRefused,
    /// An administrator changed the account ([`AccountFlows::administer_in`](super::AccountFlows::administer_in));
    /// [`FlowAudit::actor`] is who.
    Administered(AdminAction),
    /// An administrative change was refused: the product's
    /// [`AccountHooks::may_administer_in`] declined it, or the account takes no such change
    /// (a temporary password for a disabled account). Nothing else was written.
    AdministrationRefused(AdminAction),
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
            Self::PasswordReset => "password_reset",
            Self::CredentialsRemoved => "credentials_removed",
            Self::ResetRefused => "reset_refused",
            Self::PasswordChanged => "password_changed",
            Self::EmailChangeRequested => "email_change_requested",
            Self::EmailChangeCancelled => "email_change_cancelled",
            Self::EmailChanged => "email_changed",
            Self::EmailChangeRefused => "email_change_refused",
            Self::EmailCodeSent => "email_code_sent",
            Self::CreatedThroughProvider => "created_through_provider",
            Self::ProvenThroughProvider => "proven_through_provider",
            Self::IdentityLinked => "identity_linked",
            Self::Claimed => "claimed",
            Self::Administered(action) => action.as_str(),
            Self::AdministrationRefused(action) => action.refused_as_str(),
        }
    }

    /// The event of a mail of `flow`.
    pub(super) const fn mailed(flow: MailFlow) -> Self {
        match flow {
            MailFlow::PasswordReset => Self::ResetMailed,
            MailFlow::Activation => Self::ActivationMailed,
            MailFlow::AddressTaken => Self::AddressTakenNoticed,
            MailFlow::EmailChange => Self::EmailChangeRequested,
        }
    }
}

/// What [`AccountHooks::admits_in`] is asked to admit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Admission {
    /// A mail of this flow.
    Mail(MailFlow),
    /// The claim of a prepared account by this method (design §2.7), re-checked under the lock:
    /// refuse an administrator's account under [`ClaimKind::AuthoritativeEmail`], say. Its notice
    /// ([`FlowMail::AccountClaimed`]) goes with it.
    Claim(ClaimKind),
}

/// A link mail, for [`FlowMail::Link`]. `Debug` hides the link.
pub struct LinkMail<'a> {
    pub(super) flow: MailFlow,
    pub(super) account: &'a Account,
    pub(super) to: &'a str,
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

    /// The account, as read under its lock.
    #[must_use]
    pub const fn account(&self) -> &Account {
        self.account
    }

    /// The address the link goes to: the account's, or an email change's new one.
    #[must_use]
    pub const fn to(&self) -> &str {
        self.to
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
}

/// An audit entry for [`AccountHooks::flow_audit`] to compose: an event of an account, written
/// by Forge in the transaction that made it happen.
#[derive(Debug)]
pub struct FlowAudit<'a> {
    pub(super) event: AccountEvent,
    pub(super) account: AuditedAccount<'a>,
    pub(super) actor: Option<AccountId>,
    pub(super) repeat: bool,
    pub(super) key: &'a IdempotencyKey,
}

impl FlowAudit<'_> {
    /// What happened.
    #[must_use]
    pub const fn event(&self) -> AccountEvent {
        self.event
    }

    /// The account, as read under its lock: live for every event but the release of a deleted
    /// account's name. A deletion's audit names the account as it was before it.
    #[must_use]
    pub const fn account(&self) -> AuditedAccount<'_> {
        self.account
    }

    /// The administrator who made the change, for [`AccountEvent::Administered`] and
    /// [`AccountEvent::AdministrationRefused`]; `None` for the server's command line
    /// (`Actor::Offline`) and for every other event, which the account's owner (or nobody) caused.
    #[must_use]
    pub const fn actor(&self) -> Option<AccountId> {
        self.actor
    }

    /// For a mailed link ([`AccountEvent::ResetMailed`], [`AccountEvent::ActivationMailed`]):
    /// whether the live link was mailed again (`true`) or a new one (`false`). `false` for every
    /// other event.
    #[must_use]
    pub const fn is_repeat(&self) -> bool {
        self.repeat
    }

    /// The audit row's idempotency key: this event's own. Use it as
    /// [`AuditLogCreate::idempotency_key`]; Forge sets it there anyway.
    #[must_use]
    pub const fn idempotency_key(&self) -> &IdempotencyKey {
        self.key
    }
}

/// The account an audit names ([`FlowAudit::account`]).
#[derive(Clone, Copy, Debug)]
pub enum AuditedAccount<'a> {
    /// A live account (a deletion's audit: the account as it was before it).
    Live(&'a Account),
    /// A deleted account (the release of its name).
    Deleted(&'a DeletedAccount),
}

impl AuditedAccount<'_> {
    /// The internal id.
    #[must_use]
    pub const fn id(&self) -> AccountId {
        match self {
            Self::Live(account) => account.id(),
            Self::Deleted(account) => account.id(),
        }
    }

    /// The public id.
    #[must_use]
    pub const fn public_id(&self) -> AccountPublicId {
        match self {
            Self::Live(account) => account.public_id(),
            Self::Deleted(account) => account.public_id(),
        }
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
/// and the link, [`Self::flow_mail`] and [`Self::flow_audit`] compose the outbox row and the
/// audit row (unless the product's audit scope declines it), which Forge writes in the same
/// transaction (`aster_forge_mail` and `aster_forge_audit`). The activation writes its events
/// ([`AccountEvent::Activated`], a refusal, a wrong password) the same way, in its own
/// transaction. The compose hooks are synchronous and get no transaction: they cannot wait on
/// anything, so a mail is never sent from inside the delivery. The reading hooks can; keep them to
/// the product's own rows: the whole delivery must end within the policy's
/// [`DeliveryDeadline`](super::DeliveryDeadline), or it is rolled back and dropped.
///
/// One hook writes in the transaction: [`Self::remove_unactivated_in`], at the `Account` stage of
/// the removal of an account that never activated, removes the product's rows keyed to the
/// account, which only the product can find.
///
/// Lock order: the three async hooks run with the account's row already locked by Forge (the
/// removal also holds the name's hold, taken before the account). They lock the product's own
/// rows after it (the profile row, then anything else), never a row Forge locks, and never one a
/// transaction may hold while it waits for an account.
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

    /// Whether the product admits `what` for this account and profile (its email policy, a ban,
    /// its own status, its roles): `false` mails nothing, or refuses the claim. The
    /// taken-address notice is asked for every live account, whatever its standing or status (its
    /// owner should know): this decides alone whether it goes.
    fn admits_in(
        &self,
        txn: &AuthTxn<'_, AccountStage>,
        account: &Account,
        profile: &Self::Profile,
        what: Admission,
    ) -> impl Future<Output = Result<bool, Self::Error>> + Send;

    /// The outbox row of `mail`: the product's template code and payload (for a link, its URL
    /// built from [`LinkMail::link`] and its expiry; for a taken-address notice, "sign in, or
    /// reset the password") and recipient name. Forge inserts it in the delivery's transaction, so
    /// it is sent (by the outbox dispatcher, after the commit) only if the delivery commits. The
    /// key and the recipient are Forge's: it sets the row's `idempotency_key` to
    /// [`FlowMail::idempotency_key`] and its `to_address` to the account's address as read under
    /// its lock, whatever the product composed, so a mail never goes to another address and a
    /// repeat is never taken for a mail already queued.
    ///
    /// # Errors
    ///
    /// The product's error, when it cannot compose the mail; the delivery rolls back.
    fn flow_mail(
        &self,
        mail: &FlowMail<'_>,
        context: &Self::Context,
    ) -> Result<MailOutboxCreate, Self::Error>;

    /// The audit row of `audit`'s event, from the request's `context` (the client address, say).
    /// Forge inserts it in the transaction that made the event happen (the delivery, the
    /// activation, the refusal), keyed by [`FlowAudit::idempotency_key`] whatever the product
    /// composed.
    ///
    /// `None` when the product's audit scope declines the entry, read from its own configuration
    /// snapshot (audit off, or this action outside the recorded actions): Forge writes no audit row
    /// and the transaction goes on (the link is still mailed, the account still activated). That is
    /// the only reason to return `None`; an entry the product cannot compose is an error.
    ///
    /// Audit rows are append-only and keep the audit log's own retention: Forge does not delete
    /// them with the account, also not when an account that never activated is removed. Name the
    /// account by its id; put the plaintext address into the entry's details only where the
    /// product needs it.
    ///
    /// # Errors
    ///
    /// The product's error, when it cannot compose the entry; the delivery rolls back.
    fn flow_audit(
        &self,
        audit: &FlowAudit<'_>,
        context: &Self::Context,
    ) -> Result<Option<AuditLogCreate>, Self::Error>;

    /// Removes the product's rows of an account that never activated, before Forge deletes the
    /// account in the same transaction ([`AccountFlows::delete_unactivated`](super::AccountFlows::delete_unactivated)),
    /// at the `Account` stage. Delete, or detach, every row keyed to the account (keys into the
    /// account table are `RESTRICT`): its profile row and anything else of the product's; write
    /// nothing new. Async, with the transaction, because only the product knows its own rows; it
    /// runs within the removal's deadline (the policy's
    /// [`DeliveryDeadline`](super::DeliveryDeadline)). `false` keeps the account (something
    /// was granted to it): the transaction rolls back, whatever the hook wrote. A kept account
    /// stays awaiting activation for good: its window has ended, so no activation link is mailed
    /// or accepted any more; an administrator activates or deletes it.
    fn remove_unactivated_in(
        &self,
        txn: &AuthTxn<'_, AccountStage>,
        account: &Account,
    ) -> impl Future<Output = Result<bool, Self::Error>> + Send;

    /// Removes what gives access to `account` without a sign-in, when a password reset of an
    /// unproven account completes, in its transaction at the last stage of the lock order
    /// (`Identity`): sessions of the product's own kinds (Drive: WOPI sessions, upload links;
    /// Yggdrasil: its tokens), passkeys, app or `WebDAV` passwords, and the account's external
    /// identities (`aster_forge_external_auth`'s `delete_account_in`, which takes this stage).
    /// Not its second factors, which stay. Also any change of the account the product keeps
    /// pending in its own tables. Forge has already ended its own sessions (the session version),
    /// cleared the pending address and deleted every link and code of the account, on every
    /// reset. Async, with the transaction, because only the product knows its rows; it runs
    /// within the policy's [`DeliveryDeadline`](super::DeliveryDeadline), and an error rolls the
    /// reset back.
    ///
    /// Lock order: touch only rows the product's other paths lock after the account (and its
    /// profile), never one they lock first (a namespace or a team row that an upload path locks
    /// before the profile, say): delete such a row by its own key, or leave it to a task.
    fn remove_credentials_in(
        &self,
        txn: &AuthTxn<'_, IdentityStage>,
        account: &Account,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// An administrator deletes `account`
    /// ([`AccountFlows::delete_account_in`](super::AccountFlows::delete_account_in)), at the last
    /// stage of the lock order, after Forge's rows of it and the product's credentials
    /// ([`Self::remove_credentials_in`]) are gone and before its row is marked deleted: revoke
    /// public access (Drive's shares, Yggdrasil's public texture URLs) and insert the product's
    /// purge task, in this transaction, so the task and the deletion commit together, or neither
    /// does. The product's own locks (a namespace guard, say) are taken here, after the
    /// account's. **No content work here**: the purge task removes the content later, in batches, each
    /// under `AccountStore::lock_deleted`, and deletes the profile row last (design §2.9). An error
    /// rolls the whole deletion back. The lock-order rule of [`Self::remove_credentials_in`]
    /// applies.
    fn account_deleted_in(
        &self,
        txn: &AuthTxn<'_, IdentityStage>,
        account: &Account,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Whether `account` may change its address to `address` (an email change asked for, or
    /// confirmed): the product's address policy (blocked domains, an allowed-domains list), read
    /// under the account's lock. `false` refuses it, with nothing written but the audit.
    fn admits_new_address_in(
        &self,
        txn: &AuthTxn<'_, AccountStage>,
        account: &Account,
        address: &NormalizedEmail,
    ) -> impl Future<Output = Result<bool, Self::Error>> + Send;

    /// A password reset completed for `account`
    /// ([`AccountFlows::confirm_password_reset`](super::AccountFlows::confirm_password_reset)),
    /// at the last stage of the lock order, after Forge cleared what it keeps (every other link
    /// and code, the pending address) and, for an unproven account, after
    /// [`Self::remove_credentials_in`] (`credentials_removed`): clear the product's own pending
    /// changes started before the reset (its own email-change rows, say), so nothing an intruder
    /// started survives the owner's reset. Every reset calls it. The lock-order rule of
    /// [`Self::remove_credentials_in`] applies.
    fn account_recovered_in(
        &self,
        txn: &AuthTxn<'_, IdentityStage>,
        account: &Account,
        credentials_removed: bool,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Whether email codes are a second factor of `account` (feature `mfa`): the product's
    /// per-account setting, read under the account's lock at the `Flow` stage of a sign-in
    /// ([`AccountFlows::email_codes_in`](super::AccountFlows::email_codes_in),
    /// [`AccountFlows::send_email_code_in`](super::AccountFlows::send_email_code_in)). Forge asks
    /// only for an account whose address is assumed or proven: a code never goes to an address
    /// nobody vouched for. `true` makes a code needed for a sign-in without TOTP, and lets one pass
    /// it beside TOTP; return `false` for an account with TOTP to keep email codes from standing
    /// in for it.
    #[cfg(feature = "mfa")]
    fn email_code_factor_in(
        &self,
        txn: &AuthTxn<'_, crate::stage::Flow>,
        account: &Account,
    ) -> impl Future<Output = Result<bool, Self::Error>> + Send;

    /// An external provider created `account` (`aster_forge_external_auth`'s flows), held: write
    /// the product's profile row for it (its role, say), in the creating transaction, with the
    /// provider's `display_name` if it reported one. Called before the identity is linked.
    fn account_created_in(
        &self,
        txn: &AuthTxn<'_, AccountStage>,
        account: &Account,
        display_name: Option<&str>,
        context: &Self::Context,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Whether `actor` may delete `target`
    /// ([`AccountFlows::delete_account_in`](super::AccountFlows::delete_account_in)), as
    /// [`Self::may_administer_in`] decides a change: the product's rule (the last administrator,
    /// an administrator), read under the administrator's lock. `false` refuses it: audited, and
    /// nothing else written.
    fn may_delete_in(
        &self,
        txn: &AuthTxn<'_, AccountStage>,
        actor: Option<AccountId>,
        target: &Account,
    ) -> impl Future<Output = Result<bool, Self::Error>> + Send;

    /// Whether `actor` may release the name of the deleted account `target`
    /// ([`AccountFlows::release_deleted_name_in`](super::AccountFlows::release_deleted_name_in)),
    /// read under the administrator's lock. `false` refuses it: audited, and nothing else
    /// written.
    fn may_release_name_in(
        &self,
        txn: &AuthTxn<'_, AccountStage>,
        actor: Option<AccountId>,
        target: &DeletedAccount,
    ) -> impl Future<Output = Result<bool, Self::Error>> + Send;

    /// Whether `actor` may make `change` to `target` (design §2.4): the product's rule, read
    /// under the administrator's lock, with the transaction at the `Account` stage. Read the
    /// actor's and the target's profile rows (roles) by id, locking them in ascending id order,
    /// and take the product's own guards here: the last active administrator (an administrator
    /// sentinel lock, then a locking count), team or quota rules. `actor` is `None` for the
    /// server's command line, which access to the database authorizes. Asked once for each
    /// change of a batch, before any write, so `target` is the account as locked, not as the
    /// batch's earlier changes leave it. One `false` refuses the whole batch: each refused change
    /// is audited ([`AccountEvent::AdministrationRefused`]) and nothing else is written.
    fn may_administer_in(
        &self,
        txn: &AuthTxn<'_, AccountStage>,
        actor: Option<AccountId>,
        target: &Account,
        change: &AdminChange<'_>,
    ) -> impl Future<Output = Result<bool, Self::Error>> + Send;

    /// Whether running the whole transaction again may cure `error` (a deadlock in the product's
    /// statements, say). Three retries at most.
    fn is_retryable(&self, error: &Self::Error) -> bool;
}
