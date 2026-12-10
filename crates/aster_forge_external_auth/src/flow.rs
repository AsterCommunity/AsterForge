//! The values a sign-in flow passes between the product and a provider driver: the authorization
//! start, the callback and the normalized profile. Their `Debug` hides the secrets and personal
//! data they carry.

use std::fmt;

use crate::provider::MicrosoftTenantId;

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
    /// The immutable id a prepared account may be claimed by (design §2.7): crate-private, so
    /// only this crate's built-in drivers set it ([`Self::claim_id`]).
    pub(crate) claim_id: Option<ExternalId>,
    /// The Microsoft tenant that issued the token: crate-private, so only this crate's Microsoft
    /// driver sets it ([`Self::tenant`]).
    pub(crate) tenant: Option<MicrosoftTenantId>,
}

impl ExternalAuthProfile {
    /// A profile of `subject` at `identity_namespace`, without an address, names, a claim id or
    /// a tenant: for a product's own driver (its fields are public) and for tests. Only the
    /// built-in drivers report a claim id or a tenant.
    #[must_use]
    pub const fn new(identity_namespace: String, subject: String) -> Self {
        Self {
            identity_namespace,
            subject,
            email: None,
            email_verified: false,
            display_name: None,
            preferred_username: None,
            claim_id: None,
            tenant: None,
        }
    }

    /// The immutable id a prepared account may be claimed by. Only the built-in drivers report
    /// one, and only where the id can't be chosen: OIDC `sub` (discovery only), GitHub `id` (with
    /// the default subject claim), Entra `oid` (a single tenant, the token's `tid` equal to it).
    /// Generic `OAuth2`, QQ, a configured subject claim and a product's own driver give `None`.
    #[must_use]
    pub const fn claim_id(&self) -> Option<&ExternalId> {
        self.claim_id.as_ref()
    }

    /// The Microsoft tenant that issued the token: reported only by the built-in Microsoft
    /// driver, from the verified token, when its `tid` equals its issuer's tenant. A trusted
    /// tenant (`ProviderPolicy::trusted_tenant`) vouches only for sign-ins it issued.
    #[must_use]
    pub const fn tenant(&self) -> Option<&MicrosoftTenantId> {
        self.tenant.as_ref()
    }
}

/// The kind of an immutable user id a driver reports for a claim (design §2.7).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IdKind {
    /// An `OpenID` Connect `sub`, from a provider found by discovery.
    OidcSub,
    /// A GitHub user `id`.
    GithubId,
    /// A Microsoft Entra object id (`oid`) in a single tenant.
    EntraOid,
}

impl IdKind {
    /// The stored, stable name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OidcSub => "oidc_sub",
            Self::GithubId => "github_id",
            Self::EntraOid => "entra_oid",
        }
    }

    /// The kind of a stored name; `None` for one this crate does not write.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        [Self::OidcSub, Self::GithubId, Self::EntraOid]
            .into_iter()
            .find(|kind| kind.as_str() == value)
    }
}

/// Where a provider's claim ids come from: their kind and issuer ([`crate::provider::claim_source`]).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ClaimSource {
    /// The kind of id the driver reports.
    pub kind: IdKind,
    /// The issuer (identity namespace) the driver reports with it.
    pub issuer: String,
}

/// An immutable user id at one issuer: kind, issuer and id must all match for a claim.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct ExternalId {
    /// What the id is.
    pub kind: IdKind,
    /// The issuer (the identity namespace) that assigned it.
    pub issuer: String,
    /// The id.
    pub id: String,
}

impl fmt::Debug for ExternalId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExternalId")
            .field("kind", &self.kind)
            .field("issuer", &self.issuer)
            .field("id", &REDACTED)
            .finish()
    }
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
            .field("claim_id", &self.claim_id)
            .field("tenant", &self.tenant)
            .finish()
    }
}

#[cfg(test)]
mod tests;
