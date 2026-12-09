//! The values a sign-in flow passes between the product and a provider driver: the authorization
//! start, the callback and the normalized profile. Their `Debug` hides the secrets and personal
//! data they carry.

use std::fmt;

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
    pub email_verified: bool,
    /// Optional display name snapshot.
    pub display_name: Option<String>,
    /// Optional preferred username snapshot.
    pub preferred_username: Option<String>,
}

impl fmt::Debug for ExternalAuthProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExternalAuthProfile")
            .field("identity_namespace", &self.identity_namespace)
            .field("subject", &REDACTED)
            .field("email", &presence(self.email.as_ref()))
            .field("email_verified", &self.email_verified)
            .field("display_name", &presence(self.display_name.as_ref()))
            .field(
                "preferred_username",
                &presence(self.preferred_username.as_ref()),
            )
            .finish()
    }
}

#[cfg(test)]
mod tests;
