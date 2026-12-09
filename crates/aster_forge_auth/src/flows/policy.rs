//! How long links live and how often they are mailed: [`FlowPolicy`].

use aster_forge_db::schema::ReverseDns;
use aster_forge_validation::identity::username::UsernamePolicy;

use super::MailFlow;
use crate::verification::{Allowance, Lifetime, VerificationPurpose};

/// The purpose of password reset links and their allowance.
pub const PASSWORD_RESET: VerificationPurpose =
    VerificationPurpose::new(ReverseDns::new("com.astercosm.forge.auth.password-reset"));
/// The purpose of activation links and their allowance.
pub const ACTIVATION: VerificationPurpose =
    VerificationPurpose::new(ReverseDns::new("com.astercosm.forge.auth.activation"));

/// One flow's mail: the links' lifetime, and the allowance of a new link and of the live link
/// mailed again (the design's "4 new links an hour, 4 repeats a day", both after "one a minute").
/// Built from configuration, so a bad one refuses the start-up.
#[derive(Clone, Debug)]
pub struct MailPolicy {
    lifetime: Lifetime,
    new_links: Allowance,
    repeats: Allowance,
}

impl MailPolicy {
    /// Links of `lifetime`; a new one within `new_links`, the live one again within `repeats`.
    #[must_use]
    pub const fn new(lifetime: Lifetime, new_links: Allowance, repeats: Allowance) -> Self {
        Self {
            lifetime,
            new_links,
            repeats,
        }
    }

    pub(super) const fn lifetime(&self) -> Lifetime {
        self.lifetime
    }

    /// The allowance a link takes: the repeats' for the live link again, else the new links'.
    pub(super) const fn allowance(&self, repeat: bool) -> &Allowance {
        if repeat {
            &self.repeats
        } else {
            &self.new_links
        }
    }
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

/// The account flows' policy: whether password sign-in is on, the mail of each flow, and how a
/// submitted identifier is parsed. Change it at run time with
/// [`super::AccountFlows::set_policy`].
#[derive(Clone, Debug)]
pub struct FlowPolicy {
    usernames: UsernamePolicy,
    password_sign_in: PasswordSignIn,
    password_reset: MailPolicy,
    activation: MailPolicy,
}

impl FlowPolicy {
    /// A policy of these parts.
    #[must_use]
    pub const fn new(
        usernames: UsernamePolicy,
        password_sign_in: PasswordSignIn,
        password_reset: MailPolicy,
        activation: MailPolicy,
    ) -> Self {
        Self {
            usernames,
            password_sign_in,
            password_reset,
            activation,
        }
    }

    pub(super) const fn usernames(&self) -> &UsernamePolicy {
        &self.usernames
    }

    /// Whether the policy takes `flow` at all: a password reset needs password sign-in.
    pub(super) const fn takes(&self, flow: MailFlow) -> bool {
        match flow {
            MailFlow::PasswordReset => matches!(self.password_sign_in, PasswordSignIn::Enabled),
            MailFlow::Activation => true,
        }
    }

    pub(super) const fn mail(&self, flow: MailFlow) -> &MailPolicy {
        match flow {
            MailFlow::PasswordReset => &self.password_reset,
            MailFlow::Activation => &self.activation,
        }
    }
}

static PASSWORD_RESET_PURPOSE: VerificationPurpose = PASSWORD_RESET;
static ACTIVATION_PURPOSE: VerificationPurpose = ACTIVATION;

/// The purpose of `flow`'s links and allowance.
pub(super) fn purpose(flow: MailFlow) -> &'static VerificationPurpose {
    match flow {
        MailFlow::PasswordReset => &PASSWORD_RESET_PURPOSE,
        MailFlow::Activation => &ACTIVATION_PURPOSE,
    }
}
