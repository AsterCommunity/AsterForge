//! The values a sign-in flow passes between the product and a provider driver: the authorization
//! start, the callback and the normalized profile. Their `Debug` hides the secrets and personal
//! data they carry.

use std::fmt;

use crate::provider::MicrosoftTenantId;

mod evidence;

pub use evidence::{Authority, Evidence};

/// What a redacting `Debug` shows in place of a hidden value.
pub(crate) const REDACTED: &str = "<redacted>";

/// `Some("<redacted>")` for a present value: `Debug` shows only whether it is set.
fn presence<T>(value: Option<&T>) -> Option<&'static str> {
    value.map(|_| REDACTED)
}

/// Result of starting an authorization flow.
///
/// `Debug` hides every field: the URL carries the state, the nonce and the PKCE challenge.
#[derive(Clone)]
pub struct ExternalAuthAuthorizationStart {
    /// Provider authorization URL to redirect the browser to.
    pub authorization_url: String,
    /// CSRF state stored by the application for callback validation.
    pub state: String,
    /// Optional OIDC nonce stored by the application for callback validation.
    pub nonce: Option<String>,
    /// Optional PKCE verifier stored by the application for callback exchange.
    pub pkce_verifier: Option<String>,
}

impl fmt::Debug for ExternalAuthAuthorizationStart {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExternalAuthAuthorizationStart")
            .field("authorization_url", &REDACTED)
            .field("state", &REDACTED)
            .field("nonce", &presence(self.nonce.as_ref()))
            .field("pkce_verifier", &presence(self.pkce_verifier.as_ref()))
            .finish()
    }
}

/// Callback payload needed by a provider driver to exchange an authorization code.
///
/// `Debug` hides the code, the nonce, the PKCE verifier and the redirect URI.
#[derive(Clone)]
pub struct ExternalAuthCallback {
    /// Authorization code returned by the provider.
    pub code: String,
    /// Stored OIDC nonce, when the provider uses one.
    pub nonce: Option<String>,
    /// Stored PKCE verifier.
    pub pkce_verifier: Option<String>,
    /// Redirect URI used for this login flow.
    pub redirect_uri: String,
}

impl fmt::Debug for ExternalAuthCallback {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExternalAuthCallback")
            .field("code", &REDACTED)
            .field("nonce", &presence(self.nonce.as_ref()))
            .field("pkce_verifier", &presence(self.pkce_verifier.as_ref()))
            .field("redirect_uri", &REDACTED)
            .finish()
    }
}

/// Whether a provider asserted a profile's email address as verified
/// ([`ExternalAuthProfile::email_verification`]). An assertion is a claim, not proof: see
/// [`ExternalAuthProfile::evidence`] for what it vouches for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmailVerification {
    /// The provider says the address is verified.
    Verified,
    /// The provider does not say so (or the driver ignores its claim).
    Unverified,
}

/// Normalized profile returned by an external authentication provider.
///
/// `Debug` shows the identity namespace (the provider's issuer or connector) and whether the
/// email is verified; the subject, the email and the names are personal data and hidden.
#[derive(Clone)]
pub struct ExternalAuthProfile {
    /// Provider-scoped namespace used to avoid subject collisions across issuers and connectors.
    pub identity_namespace: String,
    /// Provider subject identifier.
    pub subject: String,
    /// Optional email address.
    pub email: Option<String>,
    /// Whether the provider asserted the email as verified.
    pub email_verification: EmailVerification,
    /// Optional display name snapshot.
    pub display_name: Option<String>,
    /// Optional preferred username snapshot.
    pub preferred_username: Option<String>,
    /// The Microsoft tenant that issued the token: crate-private, so only this crate's Microsoft
    /// driver sets it ([`Self::tenant`]).
    pub(crate) tenant: Option<MicrosoftTenantId>,
    /// Whether the token is its tenant's own member's and Microsoft marks its address's domain as
    /// verified by that tenant (`xms_edov`): crate-private, so only this crate's Microsoft driver
    /// sets it ([`Self::domain_owner_verified`]).
    pub(crate) domain_owner_verified: bool,
}

impl ExternalAuthProfile {
    /// A profile of `subject` at `identity_namespace`, without an address, names or a tenant: for
    /// a product's own driver (its fields are public) and for tests.
    #[must_use]
    pub const fn new(identity_namespace: String, subject: String) -> Self {
        Self {
            identity_namespace,
            subject,
            email: None,
            email_verification: EmailVerification::Unverified,
            display_name: None,
            preferred_username: None,
            tenant: None,
            domain_owner_verified: false,
        }
    }

    /// The Microsoft tenant that issued the token: reported only by the built-in Microsoft
    /// driver, from the verified token, when its `tid` equals its issuer's tenant. A trusted
    /// tenant (`ProviderPolicy::trusted_tenant`) vouches only for sign-ins it issued.
    #[must_use]
    pub const fn tenant(&self) -> Option<&MicrosoftTenantId> {
        self.tenant.as_ref()
    }

    /// Whether the token's tenant vouches for the address: reported only by the built-in
    /// Microsoft driver, for a member of the tenant (no `idp` other than the issuer, `acct` absent
    /// or 0; a B2B guest is homed elsewhere) whose `xms_edov` optional claim is `true` (the
    /// address's domain verified by the tenant). An absent claim counts as `false`.
    #[must_use]
    pub const fn domain_owner_verified(&self) -> bool {
        self.domain_owner_verified
    }
}

impl fmt::Debug for ExternalAuthProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExternalAuthProfile")
            .field("identity_namespace", &self.identity_namespace)
            .field("subject", &REDACTED)
            .field("email", &presence(self.email.as_ref()))
            .field("email_verification", &self.email_verification)
            .field("display_name", &presence(self.display_name.as_ref()))
            .field(
                "preferred_username",
                &presence(self.preferred_username.as_ref()),
            )
            .field("tenant", &self.tenant)
            .field("domain_owner_verified", &self.domain_owner_verified)
            .finish()
    }
}

#[cfg(test)]
mod tests;
