//! How long links live and how often they are mailed: [`FlowPolicy`].

use aster_forge_utils::reverse_dns::ReverseDns;
use aster_forge_utils::url::{PublicOrigin, PublicSiteOrigins, RequestOrigin};
use aster_forge_validation::identity::username::UsernamePolicy;

use super::MailFlow;
use super::error::NoOrigin;
use crate::accounts::Account;
#[cfg(feature = "external")]
use crate::accounts::lifecycle::PasswordChangeDue;
use crate::shared::setting::{DeliveryDeadline, RegistrationWindow};
#[cfg(feature = "mfa")]
use crate::verification::CodePolicy;
#[cfg(feature = "invitations")]
use crate::verification::TokenTtl;
use crate::verification::{Allowance, Lifetime, LinkPlan, Mailing, VerificationPurpose};

/// The purpose of password reset links and their allowance.
pub const PASSWORD_RESET: VerificationPurpose =
    VerificationPurpose::new(ReverseDns::new("com.astercosm.forge.auth.password-reset"));
/// The purpose of invitation links, and of the allowance of invitation mails per address.
/// Crate-private: no product names it (the invitation flows are its only users).
#[cfg(feature = "invitations")]
pub(crate) const INVITATION: VerificationPurpose =
    VerificationPurpose::new(ReverseDns::new("com.astercosm.forge.auth.invitation"));
/// The purpose of activation links and their allowance.
pub const ACTIVATION: VerificationPurpose =
    VerificationPurpose::new(ReverseDns::new("com.astercosm.forge.auth.activation"));
/// The purpose of the taken-address notices' allowance, keyed by the owner's address: its own,
/// so notices someone provokes never use up the owner's activation mail.
pub const ADDRESS_TAKEN_NOTICE: VerificationPurpose = VerificationPurpose::new(ReverseDns::new(
    "com.astercosm.forge.auth.address-taken-notice",
));

/// The purpose of email-change links and their allowance (the account's, and the new
/// address's).
pub const EMAIL_CHANGE: VerificationPurpose =
    VerificationPurpose::new(ReverseDns::new("com.astercosm.forge.auth.email-change"));

/// The purpose of the codes mailed as a second factor, and their allowance (the account's, and
/// the address's). Feature `mfa`: email codes are a second factor.
#[cfg(feature = "mfa")]
pub const EMAIL_CODE: VerificationPurpose =
    VerificationPurpose::new(ReverseDns::new("com.astercosm.forge.auth.email-code"));

/// The email codes of the second factor: the code (digits, attempts, lifetime) and how often one
/// is mailed, per account and per address alike (the design's "one a minute"). Built from
/// configuration, so a bad one refuses the start-up. Feature `mfa`: email codes are a second
/// factor.
#[cfg(feature = "mfa")]
#[derive(Clone, Debug)]
pub struct EmailCodePolicy {
    code: CodePolicy,
    allowance: Allowance,
}

#[cfg(feature = "mfa")]
impl EmailCodePolicy {
    /// Codes of `code`, mailed within `allowance` for the account and for its address each.
    #[must_use]
    pub const fn new(code: CodePolicy, allowance: Allowance) -> Self {
        Self { code, allowance }
    }

    pub(super) const fn code(&self) -> CodePolicy {
        self.code
    }

    pub(super) const fn allowance(&self) -> &Allowance {
        &self.allowance
    }
}

/// How often a flow mails its links: the allowance of a new link and of the live link mailed
/// again (the design's "4 new links an hour, 4 repeats a day", both after "one a minute").
/// Built from configuration, so a bad one refuses the start-up.
#[derive(Clone, Debug)]
pub struct LinkAllowances {
    new_links: Allowance,
    repeats: Allowance,
}

impl LinkAllowances {
    /// A new link within `new_links`, the live one again within `repeats`.
    #[must_use]
    pub const fn new(new_links: Allowance, repeats: Allowance) -> Self {
        Self { new_links, repeats }
    }

    /// The allowance `plan` takes: the repeats' for the live link again, else the new links'.
    pub(super) const fn allowance(&self, plan: &LinkPlan) -> &Allowance {
        match plan.mailing() {
            Mailing::Again => &self.repeats,
            Mailing::New => &self.new_links,
        }
    }
}

/// One flow's mail: the links' lifetime and their [`LinkAllowances`].
#[derive(Clone, Debug)]
pub struct MailPolicy {
    lifetime: Lifetime,
    allowances: LinkAllowances,
}

impl MailPolicy {
    /// Links of `lifetime`, mailed within `allowances`.
    #[must_use]
    pub const fn new(lifetime: Lifetime, allowances: LinkAllowances) -> Self {
        Self {
            lifetime,
            allowances,
        }
    }

    /// Its links, as a flow mails them.
    const fn link(&self) -> FlowLink<'_> {
        FlowLink {
            lifetime: self.lifetime,
            allowances: &self.allowances,
        }
    }
}

/// The link a flow mails an account: how long it lives, and the allowances it is mailed within.
pub(super) struct FlowLink<'p> {
    pub(super) lifetime: Lifetime,
    pub(super) allowances: &'p LinkAllowances,
}

/// The mail of the three link flows, each named, so no two can be swapped.
#[derive(Clone, Debug)]
pub struct MailPolicies {
    /// Password reset links.
    pub password_reset: MailPolicy,
    /// How often activation links are mailed. An activation link has no lifetime of its own: it
    /// lives one registration window ([`FlowPolicy::with_registration_window`], the policy's when
    /// it is mailed) and never past the account's own window end
    /// ([`registration_expires_at`](crate::accounts::Account::registration_expires_at)), after
    /// which the account is removed.
    pub activation: LinkAllowances,
    /// Email-change links. Its allowances count for the account and for the new address each;
    /// the address's slot is taken whether it gets the link (free) or its owner the notice
    /// (another account's), so both write alike.
    pub email_change: MailPolicy,
}

/// Whether the instance lets accounts sign in with a password. Without it there is nothing to
/// reset: a reset request is refused on the request path, for every address alike, and a queued
/// one is dropped by the worker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PasswordSignIn {
    /// Accounts may sign in with a password.
    Enabled,
    /// Password sign-in is off (an instance that signs in through providers only).
    Disabled,
}

/// The account flows' policy: whether password sign-in is on, the mail of each flow, how a
/// submitted identifier is parsed, how long a registration waits for its activation, and the
/// public origins mailed links point at. Change
/// it at run time with [`super::AccountFlows::set_policy`]: every part applies from the next
/// request (a registration, a delivery) on, while what was stored when a link was issued or an
/// account registered stays as it was: an account's [`registration_expires_at`], and a link's
/// expiry, which a later mailing of the same link may only shorten (never extend); so does the
/// public origin a queued mail took at its request.
///
/// [`registration_expires_at`]: crate::accounts::Account::registration_expires_at
#[derive(Clone, Debug)]
pub struct FlowPolicy {
    usernames: UsernamePolicy,
    password_sign_in: PasswordSignIn,
    mails: MailPolicies,
    #[cfg(feature = "mfa")]
    email_codes: EmailCodePolicy,
    address_taken_notices: Allowance,
    delivery_deadline: DeliveryDeadline,
    registration_window: RegistrationWindow,
    #[cfg(feature = "invitations")]
    invitation_lifetime: TokenTtl,
    #[cfg(feature = "external")]
    external_password_change: PasswordChangeDue,
    origins: PublicSiteOrigins,
}

/// The delivery deadline of a [`FlowPolicy`] that does not set one: 10 seconds.
pub const DEFAULT_DELIVERY_DEADLINE: DeliveryDeadline = DeliveryDeadline::secs::<10>();

/// The invitation lifetime of a [`FlowPolicy`] that does not set one: seven days.
#[cfg(feature = "invitations")]
pub(crate) const DEFAULT_INVITATION_LIFETIME: TokenTtl = TokenTtl::secs::<604_800>();

/// The registration window of a [`FlowPolicy`] that does not set one: one day.
pub const DEFAULT_REGISTRATION_WINDOW: RegistrationWindow = RegistrationWindow::secs::<86_400>();

impl FlowPolicy {
    /// A policy of these parts. `address_taken_notices` is how often
    /// the owner of an address is told someone tried to register with it (the design's "one an
    /// hour, three a day"). `origins` are the product's public site origins (its
    /// `public_site_url` setting), maybe none yet (a fresh install, before its setup writes them):
    /// a request that mails a link takes the one its [`RequestOrigin`] names, else the first, and
    /// is refused while there is none. The product refuses to save a configuration that turns on
    /// a link mail with no origin.
    #[must_use]
    pub const fn new(
        usernames: UsernamePolicy,
        password_sign_in: PasswordSignIn,
        mails: MailPolicies,
        #[cfg(feature = "mfa")] email_codes: EmailCodePolicy,
        address_taken_notices: Allowance,
        origins: PublicSiteOrigins,
    ) -> Self {
        Self {
            usernames,
            password_sign_in,
            mails,
            #[cfg(feature = "mfa")]
            email_codes,
            address_taken_notices,
            delivery_deadline: DEFAULT_DELIVERY_DEADLINE,
            registration_window: DEFAULT_REGISTRATION_WINDOW,
            #[cfg(feature = "invitations")]
            invitation_lifetime: DEFAULT_INVITATION_LIFETIME,
            #[cfg(feature = "external")]
            external_password_change: PasswordChangeDue::Waived,
            origins,
        }
    }

    /// The origin the links mailed for `request` point at, fixed at the request: the one it
    /// names, else the first; [`NoOrigin`] while none is configured.
    pub(crate) fn link_origin(&self, request: &RequestOrigin) -> Result<PublicOrigin, NoOrigin> {
        self.origins.for_request(request).ok_or(NoOrigin)
    }

    /// This policy with another registration window ([`DEFAULT_REGISTRATION_WINDOW`]
    /// otherwise): how long an account a registration creates awaiting activation waits for it
    /// (`AccountFlows::delete_unactivated` removes it after), and how long the name of a
    /// registration with a taken address is held, and how long an activation link lives (never
    /// past its account's own end). A registration takes the window of the policy at its moment;
    /// a later change leaves the end it was given, and applies to the activation links mailed
    /// after it.
    #[must_use]
    pub fn with_registration_window(mut self, window: RegistrationWindow) -> Self {
        self.registration_window = window;
        self
    }

    /// This policy with another invitation lifetime (seven days otherwise):
    /// how long an invitation, and its link, wait for the invitee. An issue takes the lifetime
    /// of the policy at its moment; a later change leaves the end it was given.
    #[cfg(feature = "invitations")]
    #[must_use]
    pub fn with_invitation_lifetime(mut self, lifetime: TokenTtl) -> Self {
        self.invitation_lifetime = lifetime;
        self
    }

    #[cfg(feature = "invitations")]
    pub(super) const fn invitation_lifetime(&self) -> TokenTtl {
        self.invitation_lifetime
    }

    pub(super) const fn registration_window(&self) -> RegistrationWindow {
        self.registration_window
    }

    /// This policy with another delivery deadline: how long one delivery's transaction may take,
    /// from the account's lock to the commit, the product's hooks and any deadlock retry included
    /// ([`DEFAULT_DELIVERY_DEADLINE`] otherwise). Past it, the statement in flight is cancelled on
    /// the server, the delivery rolls back and is dropped.
    #[must_use]
    pub fn with_delivery_deadline(mut self, deadline: DeliveryDeadline) -> Self {
        self.delivery_deadline = deadline;
        self
    }

    /// This policy with whether an account an external provider creates must set a local password
    /// at its first sign-in (`PasswordChangeDue::Required`): the account starts with no password
    /// and a change due (`Restriction::MustChangePassword` on its first session), and sets the
    /// first password through [`AccountFlows::change_password`](super::AccountFlows::change_password)
    /// with `PasswordChangeRequest::current` `None`. [`PasswordChangeDue::Waived`] (the default)
    /// leaves the account passwordless: the provider is how it signs in, and a password is
    /// optional. Feature `external`.
    #[cfg(feature = "external")]
    #[must_use]
    pub fn with_external_password_change(mut self, due: PasswordChangeDue) -> Self {
        self.external_password_change = due;
        self
    }

    /// Whether an account an external provider creates must set a local password at its first
    /// sign-in.
    #[cfg(feature = "external")]
    pub(super) const fn external_password_change(&self) -> PasswordChangeDue {
        self.external_password_change
    }

    /// The delivery deadline as a duration.
    pub(super) fn delivery_deadline(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.delivery_deadline.as_secs())
    }

    /// The retry of a flow's transaction: deadlocks retried, all of it within the delivery
    /// deadline (past it, the statement in flight is cancelled on the server).
    pub(super) fn delivery_retry(&self) -> aster_forge_db::retry::RetryConfig {
        aster_forge_db::retry::RetryConfig::deadlock().within(self.delivery_deadline())
    }

    pub(crate) const fn usernames(&self) -> &UsernamePolicy {
        &self.usernames
    }

    /// Whether the policy takes `flow` at all. Every flow here needs password sign-in: a reset
    /// sets a password, and an activation (and the registration it follows) needs one (D1). An
    /// instance that signs in through providers only creates its accounts through them.
    pub(super) const fn takes(&self, flow: MailFlow) -> bool {
        match flow {
            MailFlow::PasswordReset | MailFlow::Activation | MailFlow::AddressTaken => {
                matches!(self.password_sign_in, PasswordSignIn::Enabled)
            }
            // A signed-in account's own address: whatever signs it in.
            MailFlow::EmailChange => true,
        }
    }

    pub(super) const fn password_sign_in(&self) -> PasswordSignIn {
        self.password_sign_in
    }

    /// The link `flow` mails `account`; `None` for the notice, which mails no link.
    pub(super) fn link(&self, flow: MailFlow, account: &Account) -> Option<FlowLink<'_>> {
        match flow {
            MailFlow::PasswordReset => Some(self.mails.password_reset.link()),
            MailFlow::EmailChange => Some(self.email_change()),
            MailFlow::Activation => {
                let lifetime = Lifetime::new(self.registration_window.widen());
                Some(FlowLink {
                    lifetime: match account.registration_expires_at() {
                        Some(window_ends) => lifetime.not_after(window_ends),
                        // An account imported awaiting activation has no window of its own.
                        None => lifetime,
                    },
                    allowances: &self.mails.activation,
                })
            }
            MailFlow::AddressTaken => None,
        }
    }

    #[cfg(feature = "mfa")]
    pub(super) const fn email_codes(&self) -> &EmailCodePolicy {
        &self.email_codes
    }

    /// The email change's link (its own flow, which mails in the request's transaction).
    pub(super) const fn email_change(&self) -> FlowLink<'_> {
        self.mails.email_change.link()
    }

    pub(super) const fn address_taken_notices(&self) -> &Allowance {
        &self.address_taken_notices
    }
}

static PASSWORD_RESET_PURPOSE: VerificationPurpose = PASSWORD_RESET;
static ACTIVATION_PURPOSE: VerificationPurpose = ACTIVATION;
static ADDRESS_TAKEN_NOTICE_PURPOSE: VerificationPurpose = ADDRESS_TAKEN_NOTICE;
static EMAIL_CHANGE_PURPOSE: VerificationPurpose = EMAIL_CHANGE;

/// The purpose of `flow`'s links and allowance.
pub(super) fn purpose(flow: MailFlow) -> &'static VerificationPurpose {
    match flow {
        MailFlow::PasswordReset => &PASSWORD_RESET_PURPOSE,
        MailFlow::Activation => &ACTIVATION_PURPOSE,
        MailFlow::AddressTaken => &ADDRESS_TAKEN_NOTICE_PURPOSE,
        MailFlow::EmailChange => &EMAIL_CHANGE_PURPOSE,
    }
}
