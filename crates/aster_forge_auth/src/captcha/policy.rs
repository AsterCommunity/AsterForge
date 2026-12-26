//! The CAPTCHA policy: the master switch, the per-flow requirements and the challenge limits.

use aster_forge_cache::GcraFallback;
use aster_forge_captcha::ImageOptions;

use crate::shared::setting::{CaptchaMaxAttempts, CaptchaTtl};

/// The flow a CAPTCHA requirement names; resolves against the matching toggle in
/// [`CaptchaPolicy`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CaptchaRequirement {
    /// Local password login.
    Login,
    /// Public self-registration.
    Register,
    /// Accepting an invitation.
    InvitationAccept,
    /// Resending a registration activation email.
    RegisterActivationResend,
}

impl CaptchaRequirement {
    /// Every requirement in its canonical order.
    pub const ALL: [Self; 4] = [
        Self::Login,
        Self::Register,
        Self::InvitationAccept,
        Self::RegisterActivationResend,
    ];

    /// The requirement as a static `snake_case` name, for logs.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Login => "login",
            Self::Register => "register",
            Self::InvitationAccept => "invitation_accept",
            Self::RegisterActivationResend => "register_activation_resend",
        }
    }
}

/// The CAPTCHA policy a product builds from its settings: whether CAPTCHA is on, which flows
/// require it, the challenge lifetime, the answer attempts per challenge, the image render
/// options and what the attempt budget does while a shared cache is unavailable.
///
/// The master switch gates every flow: a flow is required only while `enabled` is true and its
/// own toggle is true.
#[expect(
    clippy::struct_excessive_bools,
    reason = "the master switch and each flow's switch are independent settings, as stored"
)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub struct CaptchaPolicy {
    /// The master switch.
    pub enabled: bool,
    /// Require a CAPTCHA for login (when enabled).
    pub login_required: bool,
    /// Require a CAPTCHA for self-registration (when enabled).
    pub register_required: bool,
    /// Require a CAPTCHA for accepting an invitation (when enabled).
    pub invitation_accept_required: bool,
    /// Require a CAPTCHA before resending the registration activation mail (when enabled).
    pub register_activation_resend_required: bool,
    /// The lifetime of one challenge, and the period its attempt bucket refills at.
    pub ttl: CaptchaTtl,
    /// The answers one challenge accepts.
    pub max_attempts: CaptchaMaxAttempts,
    /// The image render options (the image provider's knobs; a token provider ignores them).
    pub image: ImageOptions,
    /// What the attempt budget does while a shared cache is unavailable. The product chooses;
    /// there is no default.
    pub fallback: GcraFallback,
}

impl CaptchaPolicy {
    /// Whether `requirement` demands a challenge under this policy.
    #[must_use]
    pub const fn requires(&self, requirement: CaptchaRequirement) -> bool {
        self.enabled
            && match requirement {
                CaptchaRequirement::Login => self.login_required,
                CaptchaRequirement::Register => self.register_required,
                CaptchaRequirement::InvitationAccept => self.invitation_accept_required,
                CaptchaRequirement::RegisterActivationResend => {
                    self.register_activation_resend_required
                }
            }
    }
}
