//! What the product does inside a flow's transaction: [`AccountHooks`].

use crate::accounts::lifecycle::{AccountEvent, AdminChange, ExpiredRegistration, Permission};
use std::future::Future;

#[cfg(doc)]
use aster_forge_audit::AuditLogCreate;
use aster_forge_audit::AuditLogDraft;
#[cfg(doc)]
use aster_forge_mail::MailOutboxCreate;
use aster_forge_mail::{MailOutboxDraft, MailSupersede};
use aster_forge_utils::idempotency_key::IdempotencyKey;
use aster_forge_utils::url::PublicOrigin;
use aster_forge_validation::email::NormalizedEmail;
use chrono::{DateTime, Utc};

use super::link_page::{LinkPage, link_url};
use super::purge::PurgeStep;
use crate::AccountId;
use crate::accounts::lifecycle::ResetCredentials;
use crate::accounts::{Account, AdminActor, DeletedAccount, NewAccount};
#[cfg(feature = "external")]
use crate::external::store::ProviderId;
use crate::verification::{LinkSecret, Mailing};
use aster_forge_db::transaction::{TransactionEffects, TransactionRef};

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

    /// The audited event of a mail of this flow.
    pub(super) const fn event(self) -> AccountEvent {
        match self {
            Self::PasswordReset => AccountEvent::ResetMailed,
            Self::Activation => AccountEvent::ActivationMailed,
            Self::AddressTaken => AccountEvent::AddressTakenNoticed,
            Self::EmailChange => AccountEvent::EmailChangeRequested,
        }
    }
}

/// A mail for [`AccountHooks::flow_mail`] to compose into the product's [`MailOutboxDraft`].
/// Exhaustive, as [`MailFlow`] is.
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
    #[cfg(feature = "mfa")]
    SecondFactorRemoved(NoticeMail<'a>),
    /// A notice to the owner of another address: someone tried to change an account's address
    /// to theirs ([`AddressNotice::to`]). No link; it names no account.
    AddressInUse(AddressNotice<'a>),
    /// A notice to the account's former address that its address changed
    /// ([`AddressNotice::to`]): by its owner's confirmation, or by an administrator. No link.
    EmailChanged(AddressNotice<'a>),
    /// A sign-in's email code, to the account's address
    /// (`AccountFlows::send_email_code_in`, feature `mfa`).
    #[cfg(feature = "mfa")]
    EmailCode(CodeMail<'a>),
    /// The link that confirms an address for a sign-in through an external provider, to that
    /// address (the external sign-in's mail step, `crate::external`): no account yet. It names
    /// the provider and the external account.
    #[cfg(feature = "external")]
    ExternalMailStep(ExternalStepMail<'a>),
    /// A notice that an external provider's identity was linked to the account: a new way to sign
    /// in ("if this wasn't you, …"). No link.
    #[cfg(feature = "external")]
    SignInMethodAdded(MethodNotice<'a>),
    /// An invitation's link, to the invited address
    /// ([`AccountFlows::issue_invitation_in`](super::AccountFlows::issue_invitation_in)): no
    /// account yet. The mail is the only way the link leaves Forge, which is why accepting the
    /// invitation proves the address.
    #[cfg(feature = "invitations")]
    Invitation(InvitationMail<'a>),
}

impl FlowMail<'_> {
    /// Whom the mail goes to: the account's address, or the one a link or notice names. Forge
    /// sets [`MailOutboxCreate::to_address`] to it; the product's hook composes a
    /// [`MailOutboxDraft`] without an address.
    #[must_use]
    pub(crate) fn recipient(&self) -> &str {
        match self {
            Self::Link(mail) => mail.to,
            Self::AddressTaken(notice) | Self::PasswordChanged(notice) => notice.account.email(),
            #[cfg(feature = "mfa")]
            Self::SecondFactorRemoved(notice) => notice.account.email(),
            Self::AddressInUse(notice) | Self::EmailChanged(notice) => notice.to,
            #[cfg(feature = "mfa")]
            Self::EmailCode(mail) => mail.account.email(),
            #[cfg(feature = "external")]
            Self::SignInMethodAdded(notice) => notice.account.email(),
            #[cfg(feature = "external")]
            Self::ExternalMailStep(mail) => mail.to,
            #[cfg(feature = "invitations")]
            Self::Invitation(mail) => mail.to,
        }
    }

    /// The outbox row's idempotency key: this delivery's own, so a link mailed again is a mail
    /// of its own. Forge uses it as [`MailOutboxCreate::idempotency_key`]; the product's hook
    /// composes a [`MailOutboxDraft`] without one.
    #[must_use]
    pub(crate) const fn idempotency_key(&self) -> &IdempotencyKey {
        match self {
            Self::Link(mail) => mail.key,
            Self::AddressTaken(notice) | Self::PasswordChanged(notice) => notice.key,
            #[cfg(feature = "mfa")]
            Self::SecondFactorRemoved(notice) => notice.key,
            Self::AddressInUse(notice) | Self::EmailChanged(notice) => notice.key,
            #[cfg(feature = "mfa")]
            Self::EmailCode(mail) => mail.key,
            #[cfg(feature = "external")]
            Self::SignInMethodAdded(notice) => notice.key,
            #[cfg(feature = "external")]
            Self::ExternalMailStep(mail) => mail.key,
            #[cfg(feature = "invitations")]
            Self::Invitation(mail) => mail.key,
        }
    }

    /// Whether the mail replaces the unsent mails of its purpose to the account (#149), as Forge
    /// sets [`MailOutboxCreate::supersede`]; the product's hook composes a [`MailOutboxDraft`]
    /// without it: a link or an address-taken notice mailed again makes the unsent one obsolete;
    /// a notice of a change reports its own change, so it replaces nothing.
    #[must_use]
    pub(crate) const fn supersede(&self) -> MailSupersede {
        match self {
            Self::Link(_) | Self::AddressTaken(_) | Self::AddressInUse(_) => MailSupersede::Unsent,
            #[cfg(feature = "mfa")]
            Self::EmailCode(_) => MailSupersede::Unsent,
            #[cfg(feature = "external")]
            Self::ExternalMailStep(_) => MailSupersede::Unsent,
            // A newer invitation to the address revoked the older one with its link.
            #[cfg(feature = "invitations")]
            Self::Invitation(_) => MailSupersede::Unsent,
            Self::PasswordChanged(_) | Self::EmailChanged(_) => MailSupersede::Never,
            #[cfg(feature = "mfa")]
            Self::SecondFactorRemoved(_) => MailSupersede::Never,
            #[cfg(feature = "external")]
            Self::SignInMethodAdded(_) => MailSupersede::Never,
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

/// An invitation's link, for [`FlowMail::Invitation`]. `Debug` hides the link and the address.
#[cfg(feature = "invitations")]
pub struct InvitationMail<'a> {
    pub(super) to: &'a str,
    pub(super) origin: &'a PublicOrigin,
    pub(super) link: &'a LinkSecret,
    pub(super) expires_at: DateTime<Utc>,
    pub(super) key: &'a IdempotencyKey,
}

#[cfg(feature = "invitations")]
impl InvitationMail<'_> {
    /// The invited address the link goes to.
    #[must_use]
    pub const fn to(&self) -> &str {
        self.to
    }

    /// The link's URL to `page` (see [`LinkPage`]): the invitee's page gives the fragment's
    /// `token` back to [`AccountFlows::find_invitation`](super::AccountFlows::find_invitation).
    /// The URL carries the link's secret: it goes into the mail's payload and nowhere else, and
    /// is never logged.
    #[must_use]
    pub fn url(&self, page: LinkPage) -> String {
        link_url(self.origin, page, self.link, None)
    }

    /// When the invitation ends, for the mail to name.
    #[must_use]
    pub const fn expires_at(&self) -> DateTime<Utc> {
        self.expires_at
    }
}

#[cfg(feature = "invitations")]
impl std::fmt::Debug for InvitationMail<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("InvitationMail")
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

/// The external mail step's link, for [`FlowMail::ExternalMailStep`]. `Debug` hides the link and
/// the address.
#[cfg(feature = "external")]
pub struct ExternalStepMail<'a> {
    pub(super) to: &'a str,
    pub(super) origin: &'a PublicOrigin,
    pub(super) link: &'a LinkSecret,
    pub(super) expires_at: DateTime<Utc>,
    pub(super) provider: &'a str,
    pub(super) external_account: &'a str,
    pub(super) pending: &'a str,
    pub(super) key: &'a IdempotencyKey,
}

#[cfg(feature = "external")]
impl ExternalStepMail<'_> {
    /// The address the link goes to, and confirms.
    #[must_use]
    pub const fn to(&self) -> &str {
        self.to
    }

    /// The link's URL to `page` (see [`LinkPage`]): `#token=…&pending=…`, the pending sign-in's
    /// public id beside the secret, so the page continues that sign-in in the browser that
    /// started it.
    /// The URL carries the link's secret: it goes into the mail's payload and nowhere else, and
    /// is never logged.
    #[must_use]
    pub fn url(&self, page: LinkPage) -> String {
        link_url(self.origin, page, self.link, Some(self.pending))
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

#[cfg(feature = "external")]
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
#[cfg(feature = "external")]
#[derive(Debug)]
pub struct MethodNotice<'a> {
    pub(super) account: &'a Account,
    pub(super) provider: &'a str,
    pub(super) external_account: &'a str,
    pub(super) key: &'a IdempotencyKey,
}

#[cfg(feature = "external")]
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
#[cfg(feature = "mfa")]
pub struct CodeMail<'a> {
    pub(super) account: &'a Account,
    pub(super) code: &'a str,
    pub(super) expires_at: DateTime<Utc>,
    pub(super) key: &'a IdempotencyKey,
}

#[cfg(feature = "mfa")]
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

#[cfg(feature = "mfa")]
impl std::fmt::Debug for CodeMail<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CodeMail")
            .field("account", &self.account.id())
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

/// A link mail, for [`FlowMail::Link`]. `Debug` hides the link.
pub struct LinkMail<'a> {
    pub(super) flow: MailFlow,
    pub(super) account: &'a Account,
    pub(super) to: &'a str,
    pub(super) origin: &'a PublicOrigin,
    pub(super) link: &'a LinkSecret,
    pub(super) expires_at: DateTime<Utc>,
    pub(super) mailing: Mailing,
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

    /// The link's URL to `page`, the product's page for [`Self::flow`] (see [`LinkPage`]):
    /// the public origin fixed at the request (the one it named, else the policy's first), the
    /// page, and the secret in the fragment.
    /// The URL carries the link's secret: it goes into the mail's payload and nowhere else, and
    /// is never logged.
    #[must_use]
    pub fn url(&self, page: LinkPage) -> String {
        link_url(self.origin, page, self.link, None)
    }

    /// When the link stops working, for the mail to name.
    #[must_use]
    pub const fn expires_at(&self) -> DateTime<Utc> {
        self.expires_at
    }

    /// Whether the live link is mailed again (`true`) or a new one (`false`).
    #[must_use]
    pub const fn is_repeat(&self) -> bool {
        matches!(self.mailing, Mailing::Again)
    }
}

/// The external identity an [`AccountEvent::IdentityLinked`] or [`AccountEvent::IdentityUnlinked`]
/// audit names, from [`FlowAudit::identity`]: its provider, the namespace (issuer) of its subject,
/// and the subject itself (`Debug` hides the subject).
#[cfg(feature = "external")]
#[derive(Clone, Copy)]
pub struct IdentityAudit<'a> {
    provider: ProviderId,
    namespace: &'a str,
    subject: &'a str,
}

#[cfg(feature = "external")]
impl std::fmt::Debug for IdentityAudit<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("IdentityAudit")
            .field("provider", &self.provider)
            .field("namespace", &self.namespace)
            .finish_non_exhaustive()
    }
}

#[cfg(feature = "external")]
impl<'a> IdentityAudit<'a> {
    /// The identity's `provider`, `namespace` and `subject`, as stored on its row.
    pub(crate) const fn new(provider: ProviderId, namespace: &'a str, subject: &'a str) -> Self {
        Self {
            provider,
            namespace,
            subject,
        }
    }

    /// The provider the identity was linked through: the product's provider row id.
    #[must_use]
    pub const fn provider(&self) -> ProviderId {
        self.provider
    }

    /// Who issued the subject: an `OpenID` Connect issuer, `qq:<client id>`, or an `OAuth2`
    /// origin.
    #[must_use]
    pub const fn namespace(&self) -> &'a str {
        self.namespace
    }

    /// The subject at the provider (its user id there).
    #[must_use]
    pub const fn subject(&self) -> &'a str {
        self.subject
    }
}

/// An audit entry for [`AccountHooks::flow_audit`] to compose: an event of an account, written
/// by Forge in the transaction that made it happen.
#[derive(Debug)]
pub struct FlowAudit<'a> {
    pub(super) event: AccountEvent,
    pub(super) account: AuditedAccount<'a>,
    pub(super) actor: Option<AccountId>,
    /// How the link was mailed, for a mailed link's event; `None` for every other event.
    pub(super) mailing: Option<Mailing>,
    /// The external identity the event names, for [`AccountEvent::IdentityLinked`] and
    /// [`AccountEvent::IdentityUnlinked`]; `None` for every other event. Borrowed so a flow's
    /// future grows by a pointer only.
    #[cfg(feature = "external")]
    pub(super) identity: Option<&'a IdentityAudit<'a>>,
    pub(super) key: &'a IdempotencyKey,
}

impl FlowAudit<'_> {
    /// What happened.
    #[must_use]
    pub const fn event(&self) -> AccountEvent {
        self.event
    }

    /// The account, as read under its lock: live for every event but the release of a deleted
    /// account's name, a refused creation (the account it would have made) and a refused
    /// invitation (the address it would have invited). A deletion's audit names the account as it
    /// was before it.
    #[must_use]
    pub const fn account(&self) -> AuditedAccount<'_> {
        self.account
    }

    /// The administrator who made the request, for [`AccountEvent::Administered`] and
    /// [`AccountEvent::AdministrationRefused`] (the [`AdminActor`]'s account); `None` for the
    /// server's command line and for every other event, which the account's owner (or nobody)
    /// caused.
    #[must_use]
    pub const fn actor(&self) -> Option<AccountId> {
        self.actor
    }

    /// For a mailed link ([`AccountEvent::ResetMailed`], [`AccountEvent::ActivationMailed`]):
    /// whether the live link was mailed again (`true`) or a new one (`false`). `false` for every
    /// other event.
    #[must_use]
    pub const fn is_repeat(&self) -> bool {
        matches!(self.mailing, Some(Mailing::Again))
    }

    /// The external identity the event names, for [`AccountEvent::IdentityLinked`] and
    /// [`AccountEvent::IdentityUnlinked`]: its provider, namespace and subject. `None` for every
    /// other event.
    #[cfg(feature = "external")]
    #[must_use]
    pub const fn identity(&self) -> Option<&IdentityAudit<'_>> {
        self.identity
    }

    /// The audit row's idempotency key: this event's own. Forge uses it as
    /// [`AuditLogCreate::idempotency_key`]; the product's hook composes an [`AuditLogDraft`]
    /// without one.
    #[must_use]
    pub(crate) const fn idempotency_key(&self) -> &IdempotencyKey {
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
    /// The account a refused creation would have made
    /// ([`AccountEvent::AdministrationRefused`] with `AdminAction::Create`): it has no id; name
    /// it by its username.
    NotCreated(&'a NewAccount<'a>),
    /// The address a refused invitation would have invited
    /// ([`AccountEvent::AdministrationRefused`] with `AdminAction::Invite`): no account has it;
    /// name it by the address.
    #[cfg(feature = "invitations")]
    NotInvited(&'a NormalizedEmail),
}

impl AuditedAccount<'_> {
    /// The internal id; `None` for [`Self::NotCreated`] and `NotInvited` (feature `invitations`).
    #[must_use]
    pub const fn id(&self) -> Option<AccountId> {
        match self {
            Self::Live(account) => Some(account.id()),
            Self::Deleted(account) => Some(account.id()),
            Self::NotCreated(_) => None,
            #[cfg(feature = "invitations")]
            Self::NotInvited(_) => None,
        }
    }
}

impl std::fmt::Debug for LinkMail<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LinkMail")
            .field("flow", &self.flow)
            .field("expires_at", &self.expires_at)
            .field("mailing", &self.mailing)
            .finish_non_exhaustive()
    }
}

/// What an administrator asks to do, for [`AccountHooks::may_administer_in`]. Exhaustive: the
/// product matches every request, so a new one is a compile error there, not one it allows
/// unread.
#[derive(Clone, Copy, Debug)]
pub enum AdminRequest<'a> {
    /// Create `new` (`AccountFlows::create_account_in`).
    Create {
        /// The account to create, assumed, with its password.
        new: &'a NewAccount<'a>,
    },
    /// Make `change` to `target` (`AccountFlows::administer_in`), one change of a batch.
    Change {
        /// The account, as locked.
        target: &'a Account,
        /// The change.
        change: &'a AdminChange<'a>,
    },
    /// Delete `target` (`AccountFlows::delete_account_in`).
    Delete {
        /// The account, as locked.
        target: &'a Account,
    },
    /// Release the name of the deleted account `target`
    /// (`AccountFlows::release_deleted_name_in`).
    ReleaseName {
        /// The deleted account, as locked.
        target: &'a DeletedAccount,
    },
    /// Invite `email` (`AccountFlows::issue_invitation_in`). Revoking an invitation asks nothing:
    /// it only takes access away, so the product's route guard is enough.
    #[cfg(feature = "invitations")]
    Invite {
        /// The address to invite.
        email: &'a NormalizedEmail,
    },
}

/// The product's part of the account flows. No method has a default body; an error rolls the
/// whole delivery back.
///
/// Every hook that gets the transaction gets it as a `TransactionRef`, for the product's own SQL
/// only: Forge already holds the locks each hook's doc names, in Forge's lock order, and the
/// product never names a lock stage (#704).
///
/// Under the account's lock, in this order: [`Self::lock_profile_in`] and [`Self::admits_in`]
/// read the product's rows, in the transaction; then, after the allowance
/// and the link, [`Self::flow_mail`] and [`Self::flow_audit`] compose the outbox row and the
/// audit row (unless the product's audit scope declines it), which Forge writes in the same
/// transaction (`aster_forge_mail` and `aster_forge_audit`). [`Self::flow_mail`] receives the
/// profile the delivery locked, so the mail can greet by it and name its envelope recipient;
/// every mail composed outside a delivery gets [`Self::flow_mail`]'s `None`. The activation
/// writes its events ([`AccountEvent::Activated`], a refusal, a wrong password) the same way, in
/// its own transaction. The compose hooks are synchronous and get no transaction: they cannot wait on
/// anything, so a mail is never sent from inside the delivery. The reading hooks can; keep them to
/// the product's own rows: the whole delivery must end within the policy's
/// [`DeliveryDeadline`](super::DeliveryDeadline), or it is rolled back and dropped.
///
/// One hook writes in the transaction: [`Self::remove_unactivated_in`], under the account's lock in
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
    /// What one batch of the account purge records for after its commit
    /// ([`TransactionEffects`]: a stored object released only once the commit is confirmed),
    /// built for each batch by [`Self::purge_effects`]. `()` when the product's purge has none.
    type PurgeEffects: TransactionEffects + Send;

    /// Locks and reads the product's profile row of `account` (`FOR UPDATE`): `None` when there
    /// is none, and nothing is mailed.
    fn lock_profile_in(
        &self,
        txn: TransactionRef<'_>,
        account: &Account,
    ) -> impl Future<Output = Result<Option<Self::Profile>, Self::Error>> + Send;

    /// Whether the product admits `flow` for this account and profile (its email policy, a ban,
    /// its own status): `false` mails nothing. The taken-address notice is asked for every live
    /// account, whatever its standing or status (its owner should know): this decides alone
    /// whether it goes.
    fn admits_in(
        &self,
        txn: TransactionRef<'_>,
        account: &Account,
        profile: &Self::Profile,
        flow: MailFlow,
    ) -> impl Future<Output = Result<bool, Self::Error>> + Send;

    /// Whether `account` has a passkey the product holds, a way to confirm it is you in place
    /// ([`AccountFlows::reverify_methods`](super::AccountFlows::reverify_methods)): Forge does
    /// not verify `WebAuthn` assertions and keeps no passkey rows (#529), so only the product
    /// knows. Read without a lock: the answer is a hint for the confirmation prompt, and the
    /// passkey assertion the product verifies is the authority
    /// ([`AccountStore::reverify`](crate::accounts::AccountStore::reverify) and the
    /// second-factor step check what they are given as always). Return `false` without passkeys.
    ///
    /// # Errors
    ///
    /// The product's error, when it cannot read its rows.
    fn has_passkey(
        &self,
        account: &Account,
    ) -> impl Future<Output = Result<bool, Self::Error>> + Send;

    /// The draft of the outbox row of `mail`: the product's template code, payload (for a link,
    /// its URL from [`LinkMail::url`] and its expiry; for a taken-address notice, "sign in, or
    /// reset the password") and optional recipient name. Forge inserts it in the delivery's
    /// transaction, so it is sent (by the outbox dispatcher, after the commit) only if the
    /// delivery commits. The key, the recipient and the supersede rule are Forge's, not the
    /// hook's: Forge sets the row's `idempotency_key` to the flow's own key, its
    /// `to_address` to the account's address as read under its lock, and its `supersede` from
    /// the flow, so a mail never goes to another address, a resend replaces its unsent
    /// predecessor, and a repeat is never taken for a mail already queued.
    ///
    /// `profile` is the product's profile row [`Self::lock_profile_in`] locked for the mail's
    /// delivery, the same row [`Self::admits_in`] judged, when the mail is a deferred delivery's:
    /// a password reset or activation link mailed again (a registration's activation mail arrives
    /// the same way), or a taken-address notice. Every other mail is composed outside a delivery
    /// that locks a profile and gets `None` — an email change's link and notices, the notices of
    /// changes, a sign-in's email code, the external mail step and its linked notice, an
    /// invitation — and names its recipient by the account's username, or not at all.
    ///
    /// # Errors
    ///
    /// The product's error, when it cannot compose the mail; the delivery rolls back.
    fn flow_mail(
        &self,
        mail: &FlowMail<'_>,
        profile: Option<&Self::Profile>,
        context: &Self::Context,
    ) -> Result<MailOutboxDraft, Self::Error>;

    /// The draft of the audit row of `audit`'s event, from the request's `context` (the client
    /// address, say). Forge inserts it in the transaction that made the event happen (the
    /// delivery, the activation, the refusal), keyed by the flow's own event key.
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
    /// One entry is composed ahead of its event (feature `mfa`): `AccountEvent::ProvenByEmailCode`,
    /// which `AccountFlows::email_codes_in` composes when it offers
    /// email codes to an account whose address is assumed, from the account as locked then (its
    /// address still assumed, before any proof). It is written only if a code then proves the
    /// address, dated by the audit store when written, and often never is (the sign-in uses
    /// another factor, or none passes).
    ///
    /// # Errors
    ///
    /// The product's error, when it cannot compose the entry; the delivery rolls back.
    fn flow_audit(
        &self,
        audit: &FlowAudit<'_>,
        context: &Self::Context,
    ) -> Result<Option<AuditLogDraft>, Self::Error>;

    /// Removes the product's rows of an account that never activated, before Forge deletes the
    /// account in the same transaction ([`AccountFlows::delete_unactivated`](super::AccountFlows::delete_unactivated)),
    /// under the account's lock. Delete, or detach, every row keyed to the account (keys into the
    /// account table are `RESTRICT`): its profile row and anything else of the product's; write
    /// nothing new. Async, with the transaction, because only the product knows its own rows; it
    /// runs within the removal's deadline (the policy's
    /// [`DeliveryDeadline`](super::DeliveryDeadline)). [`ExpiredRegistration::Keep`] keeps the
    /// account (something was granted to it): the transaction rolls back, whatever the hook
    /// wrote. A kept account stays awaiting activation for good: its window has ended, so no
    /// activation link is mailed or accepted any more; an administrator activates or deletes it.
    fn remove_unactivated_in(
        &self,
        txn: TransactionRef<'_>,
        account: &Account,
    ) -> impl Future<Output = Result<ExpiredRegistration, Self::Error>> + Send;

    /// Removes what gives access to `account` without a sign-in, when its credentials go (a
    /// password reset of an account whose address is neither proven nor assumed, the account's
    /// deletion, or an administrator's
    /// temporary password with `OtherWaysIn::Remove`), in that transaction, after every Forge
    /// lock of it (the last
    /// stage of Forge's lock order): sessions of the product's own kinds (Drive: WOPI sessions,
    /// upload links; Yggdrasil: its tokens), passkeys, app or `WebDAV` passwords. Not its second
    /// factors, which stay. Also any change of the account the product keeps pending in its own
    /// tables. Forge has already ended its own sessions (the session version), cleared the pending
    /// address and deleted every link and code of the account, on every reset, and, with feature
    /// `external`, the account's external identities, just before this hook. Async, with the transaction, because only the product knows its rows; it runs
    /// within the policy's [`DeliveryDeadline`](super::DeliveryDeadline), and an error rolls the
    /// reset back.
    ///
    /// Lock order: touch only rows the product's other paths lock after the account (and its
    /// profile), never one they lock first (a namespace or a team row that an upload path locks
    /// before the profile, say): delete such a row by its own key, or leave it to a task.
    fn remove_credentials_in(
        &self,
        txn: TransactionRef<'_>,
        account: &Account,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// An administrator deletes `account`
    /// ([`AccountFlows::delete_account_in`](super::AccountFlows::delete_account_in)), after every
    /// Forge lock of it, after Forge's rows of it and the product's credentials
    /// ([`Self::remove_credentials_in`]) are gone and before its row is marked deleted: revoke
    /// public access (Drive's shares, Yggdrasil's public texture URLs), in this transaction. The
    /// product's own locks (a namespace guard, say) are taken here, after the account's. **No
    /// content work here**: Forge queues the account purge in the same transaction
    /// ([`AccountPurge`](super::AccountPurge)), which removes the content later through
    /// [`Self::purge_deleted_in`] (design §2.9). An error rolls the whole deletion back. The
    /// lock-order rule of [`Self::remove_credentials_in`] applies.
    fn account_deleted_in(
        &self,
        txn: TransactionRef<'_>,
        account: &Account,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// The effects one batch of the account purge records into ([`Self::purge_deleted_in`]),
    /// applied once its transaction ends, by its outcome.
    fn purge_effects(&self) -> Self::PurgeEffects;

    /// One batch of the purge of the deleted `account`'s content
    /// ([`AccountPurge`](super::AccountPurge), the task a deletion queues), in a transaction of
    /// its own that holds the deleted account's lock (`AccountStore::lock_deleted`): delete the
    /// product's rows of the account (its content, its profile row last), and record in `effects`
    /// what goes only after the commit (a stored object to release). Answer
    /// [`PurgeStep::More`](super::PurgeStep::More) to have the next batch run in a new
    /// transaction, [`PurgeStep::Done`](super::PurgeStep::Done) when nothing is left. Forge has
    /// nothing of the account left to delete: its row stays, as a deletion's, for the keys that
    /// point at it. A batch runs at least once, not exactly once (a task may run again after a
    /// lost lease or a crash): find what is left, never assume where the last batch stopped. The
    /// lock-order rule of [`Self::remove_credentials_in`] applies.
    ///
    /// # Errors
    ///
    /// The product's error; the batch rolls back, and [`Self::is_retryable`] decides whether the
    /// task tries again by itself.
    fn purge_deleted_in(
        &self,
        txn: TransactionRef<'_>,
        account: &DeletedAccount,
        effects: &mut Self::PurgeEffects,
    ) -> impl Future<Output = Result<PurgeStep, Self::Error>> + Send;

    /// Whether `account` may change its address to `address` (an email change asked for, or
    /// confirmed): the product's address policy (blocked domains, an allowed-domains list), read
    /// under the account's lock. `false` refuses it, with nothing written but the audit.
    fn admits_new_address_in(
        &self,
        txn: TransactionRef<'_>,
        account: &Account,
        address: &NormalizedEmail,
    ) -> impl Future<Output = Result<bool, Self::Error>> + Send;

    /// A password reset completed for `account`
    /// ([`AccountFlows::confirm_password_reset`](super::AccountFlows::confirm_password_reset)),
    /// after every Forge lock of it, after Forge cleared what it keeps (every other link
    /// and code, the pending address) and, for an account whose address is neither proven nor
    /// assumed, after [`Self::remove_credentials_in`] ([`ResetCredentials::Removed`]): clear the
    /// product's own pending
    /// changes started before the reset (its own email-change rows, say), so nothing an intruder
    /// started survives the owner's reset. Every reset calls it. The lock-order rule of
    /// [`Self::remove_credentials_in`] applies.
    fn account_recovered_in(
        &self,
        txn: TransactionRef<'_>,
        account: &Account,
        credentials: ResetCredentials,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Whether email codes are a second factor of `account` (feature `mfa`): the product's
    /// per-account setting, read under the account's lock during a sign-in
    /// ([`AccountFlows::email_codes_in`](super::AccountFlows::email_codes_in),
    /// [`AccountFlows::send_email_code_in`](super::AccountFlows::send_email_code_in)). Forge asks
    /// only for an account whose address is assumed or proven: a code never goes to an address
    /// nobody vouched for. `true` makes a code needed for a sign-in without TOTP, and lets one pass
    /// it beside TOTP; return `false` for an account with TOTP to keep email codes from standing
    /// in for it.
    #[cfg(feature = "mfa")]
    fn email_code_factor_in(
        &self,
        txn: TransactionRef<'_>,
        account: &Account,
    ) -> impl Future<Output = Result<bool, Self::Error>> + Send;

    /// An external provider created `account` (the external sign-in, `crate::external`), held:
    /// write the product's profile row for it (its role, say), in the creating transaction, with
    /// the provider's `display_name` if it reported one. Called before the identity is linked.
    #[cfg(feature = "external")]
    fn account_created_in(
        &self,
        txn: TransactionRef<'_>,
        account: &Account,
        display_name: Option<&str>,
        context: &Self::Context,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Whether `actor` may make `request` (design §2.4): the product's one rule for every
    /// administrative request, the last active administrator, say, written once. It runs under
    /// the actor's lock (the account flows judged its session there; the command line has none),
    /// and for [`AdminRequest::Change`], [`AdminRequest::Delete`] and [`AdminRequest::ReleaseName`]
    /// also under the target's lock, both in ascending id order. The transaction is for the
    /// product's own SQL only: read the actor's and the target's profile rows (roles) by id,
    /// locking them in ascending id order, and take the product's guards here (an administrator
    /// sentinel lock, then a locking count; team or quota rules). Account rows are read through
    /// the `AccountStore`'s plain reads (`find_many_in`) on it, never locked.
    ///
    /// [`Permission::Refused`] refuses the request: audited
    /// ([`AccountEvent::AdministrationRefused`]), nothing else written. A batch asks once for
    /// each change, before any write, so `target` is the account as locked, not as the batch's
    /// earlier changes leave it, and one refusal refuses the batch (each refused change audited).
    /// A creation asks before its name is claimed, an invitation before its address's allowance.
    ///
    /// An [`AdminChange::TemporaryPassword`] or a required [`AdminChange::PasswordChange`] also
    /// ends the access review a password reset made due: a product that lets only some
    /// administrators vouch for an account under review refuses it for the others when
    /// `target.access_review_due()`.
    fn may_administer_in(
        &self,
        txn: TransactionRef<'_>,
        actor: AdminActor,
        request: AdminRequest<'_>,
    ) -> impl Future<Output = Result<Permission, Self::Error>> + Send;

    /// Whether running the whole transaction again may cure `error` (a deadlock in the product's
    /// statements, say). Three retries at most.
    fn is_retryable(&self, error: &Self::Error) -> bool;
}
