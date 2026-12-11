//! Provider driver trait and the provider configuration and test values it takes and returns.

use super::kind::{ExternalAuthProtocol, ExternalAuthProviderKind, ExternalAuthProviderOptions};
use super::normalize::EndpointRequirement;
use crate::flow::{
    ExternalAuthAuthorizationStart, ExternalAuthCallback, ExternalAuthProfile, REDACTED,
};
use crate::{ExternalAuthError, Result};
use async_trait::async_trait;
use serde::Serialize;
use std::fmt;

/// Static metadata that describes a provider driver's capabilities and configuration needs.
#[expect(
    clippy::struct_excessive_bools,
    reason = "These booleans are independent provider capabilities and configuration requirements exposed to registry consumers."
)]
#[derive(Clone, Debug)]
pub struct ExternalAuthProviderDescriptor {
    /// Provider kind handled by the driver.
    pub kind: ExternalAuthProviderKind,
    /// Protocol family used by the driver.
    pub protocol: ExternalAuthProtocol,
    /// Human-readable provider name.
    pub display_name: &'static str,
    /// Short capability summary suitable for admin UI surfaces.
    pub description: &'static str,
    /// Default scopes used when a provider config leaves scopes empty.
    pub default_scopes: &'static str,
    /// Whether an issuer URL must be supplied by administrators.
    pub issuer_url_required: bool,
    /// Whether administrators may manually configure OAuth/OIDC endpoints.
    pub manual_endpoint_configuration_supported: bool,
    /// Whether the authorization endpoint is required.
    pub authorization_url_required: bool,
    /// Whether the token endpoint is required.
    pub token_url_required: bool,
    /// Whether the userinfo endpoint is required.
    pub userinfo_url_required: bool,
    /// Whether provider discovery is supported.
    pub supports_discovery: bool,
    /// Whether the authorization flow uses PKCE.
    pub supports_pkce: bool,
    /// Whether profile extraction can use an email-verified claim.
    pub supports_email_verified_claim: bool,
}

/// A URL field of a provider configuration whose presence the descriptor governs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderEndpoint {
    /// `issuer_url`.
    Issuer,
    /// `authorization_url`.
    Authorization,
    /// `token_url`.
    Token,
    /// `userinfo_url`.
    Userinfo,
}

impl ProviderEndpoint {
    /// The endpoint's provider field name, as an input refusal names it.
    #[must_use]
    pub const fn field(self) -> &'static str {
        match self {
            Self::Issuer => "issuer_url",
            Self::Authorization => "authorization_url",
            Self::Token => "token_url",
            Self::Userinfo => "userinfo_url",
        }
    }
}

impl ExternalAuthProviderDescriptor {
    /// Whether administrators must, may, or must not set `endpoint` for this provider kind.
    ///
    /// Pass the answer to [`normalize_issuer_url_input`] or [`normalize_manual_endpoint_input`].
    /// An issuer is never refused: a provider kind that does not require one still accepts it.
    ///
    /// [`normalize_issuer_url_input`]: super::normalize::normalize_issuer_url_input
    /// [`normalize_manual_endpoint_input`]: super::normalize::normalize_manual_endpoint_input
    #[must_use]
    pub const fn requirement(&self, endpoint: ProviderEndpoint) -> EndpointRequirement {
        let (required, settable) = match endpoint {
            ProviderEndpoint::Issuer => (self.issuer_url_required, true),
            ProviderEndpoint::Authorization => (
                self.authorization_url_required,
                self.manual_endpoint_configuration_supported,
            ),
            ProviderEndpoint::Token => (
                self.token_url_required,
                self.manual_endpoint_configuration_supported,
            ),
            ProviderEndpoint::Userinfo => (
                self.userinfo_url_required,
                self.manual_endpoint_configuration_supported,
            ),
        };
        if required {
            EndpointRequirement::Required
        } else if settable {
            EndpointRequirement::Optional
        } else {
            EndpointRequirement::Unsupported
        }
    }
}

/// Runtime configuration used by provider drivers.
///
/// The value is intentionally independent from persistence. Application crates can keep their own
/// schema, encrypted secret handling, `OpenAPI` shape, and migration behavior, then construct this
/// config immediately before invoking a provider driver.
#[derive(Clone)]
pub struct ExternalAuthProviderConfig {
    /// Product-owned provider id, carried through for logging and app-level correlation.
    pub id: i64,
    /// Product-owned stable provider key.
    pub key: String,
    /// Provider kind selected by the application.
    pub provider_kind: ExternalAuthProviderKind,
    /// Protocol selected by the application.
    pub protocol: ExternalAuthProtocol,
    /// Connector-specific decoded options.
    pub options: ExternalAuthProviderOptions,
    /// Issuer URL for OIDC-style providers.
    pub issuer_url: Option<String>,
    /// Authorization endpoint for manual `OAuth2` providers.
    pub authorization_url: Option<String>,
    /// Token endpoint for manual `OAuth2` providers.
    pub token_url: Option<String>,
    /// Userinfo endpoint for manual `OAuth2` providers.
    pub userinfo_url: Option<String>,
    /// OAuth/OIDC client id.
    pub client_id: String,
    /// Optional OAuth/OIDC client secret.
    pub client_secret: Option<String>,
    /// Space-separated scope list.
    pub scopes: String,
    /// Optional profile claim name or JSON pointer used as the subject.
    pub subject_claim: Option<String>,
    /// Optional profile claim name or JSON pointer used as the preferred username.
    pub username_claim: Option<String>,
    /// Optional profile claim name or JSON pointer used as the display name.
    pub display_name_claim: Option<String>,
    /// Optional profile claim name or JSON pointer used as the email address.
    pub email_claim: Option<String>,
    /// Optional profile claim name or JSON pointer used as the email verification flag.
    pub email_verified_claim: Option<String>,
    /// Optional profile claim name reserved for group extraction by application crates.
    pub groups_claim: Option<String>,
    /// Optional profile claim name reserved for avatar URL extraction by application crates.
    pub avatar_url_claim: Option<String>,
    /// Optional application-owned User-Agent for outbound provider API requests.
    pub outbound_http_user_agent: Option<String>,
    /// Trusted product transport. Its UA, redirect, proxy, TLS, timeout and observation
    /// policies take precedence over the fallback UA above. Never supplied by an untrusted plugin.
    #[cfg(any(feature = "oauth2", feature = "oidc"))]
    pub outbound_http_client: Option<aster_forge_http::HttpClient>,
}

impl fmt::Debug for ExternalAuthProviderConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExternalAuthProviderConfig")
            .field("id", &self.id)
            .field("key", &self.key)
            .field("provider_kind", &self.provider_kind)
            .field("protocol", &self.protocol)
            .field("options", &self.options)
            .field("issuer_url", &self.issuer_url)
            .field("authorization_url", &self.authorization_url)
            .field("token_url", &self.token_url)
            .field("userinfo_url", &self.userinfo_url)
            .field("client_id", &self.client_id)
            .field(
                "client_secret",
                &self.client_secret.as_ref().map(|_| REDACTED),
            )
            .field("scopes", &self.scopes)
            .field("subject_claim", &self.subject_claim)
            .field("username_claim", &self.username_claim)
            .field("display_name_claim", &self.display_name_claim)
            .field("email_claim", &self.email_claim)
            .field("email_verified_claim", &self.email_verified_claim)
            .field("groups_claim", &self.groups_claim)
            .field("avatar_url_claim", &self.avatar_url_claim)
            .field("outbound_http_user_agent", &self.outbound_http_user_agent)
            .finish_non_exhaustive()
    }
}

impl ExternalAuthProviderConfig {
    /// Returns a non-empty issuer URL or a validation error.
    ///
    /// # Errors
    ///
    /// Returns [`ExternalAuthError`] when the provider configuration has no issuer URL.
    pub fn require_issuer_url(&self) -> Result<&str> {
        self.issuer_url
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .ok_or(ExternalAuthError::invalid(
                "issuer_url",
                crate::ExternalAuthFieldProblem::Empty,
            ))
    }
}

/// The marker `Debug` prints in place of a secret or personal value.
/// Single provider health/test check.
#[derive(Clone, Debug, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
pub struct ExternalAuthProviderTestCheck {
    /// Machine-readable check name.
    pub name: String,
    /// Whether the check passed.
    pub success: bool,
    /// Human-readable check result.
    pub message: String,
}

/// Provider health/test result returned to admin tooling.
#[derive(Clone, Debug, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
pub struct ExternalAuthProviderTestResult {
    /// Display name of the tested provider driver.
    pub provider: String,
    /// Effective issuer URL, when applicable.
    pub issuer: Option<String>,
    /// Effective authorization endpoint, when applicable.
    pub authorization_endpoint: Option<String>,
    /// Effective token endpoint, when applicable.
    pub token_endpoint: Option<String>,
    /// Effective userinfo endpoint, when applicable.
    pub userinfo_endpoint: Option<String>,
    /// Number of discovered JWKS keys, when applicable.
    pub jwks_key_count: Option<usize>,
    /// Individual test checks.
    pub checks: Vec<ExternalAuthProviderTestCheck>,
}

/// External authentication provider driver.
///
/// The driver contract is intentionally expressed in runtime DTOs rather than application database
/// models. Product crates adapt their stored provider rows into [`ExternalAuthProviderConfig`],
/// then call a registered driver to start authorization, exchange callbacks, or validate provider
/// configuration.
#[async_trait]
pub trait ExternalAuthProviderDriver: Send + Sync {
    /// Returns the provider kind handled by this driver.
    fn kind(&self) -> ExternalAuthProviderKind;

    /// Returns static provider metadata and capability flags.
    fn descriptor(&self) -> ExternalAuthProviderDescriptor;

    /// Builds an authorization URL and state values for a browser redirect.
    async fn start_authorization(
        &self,
        provider: &ExternalAuthProviderConfig,
        redirect_uri: &str,
    ) -> Result<ExternalAuthAuthorizationStart>;

    /// Exchanges a callback authorization code and returns a normalized profile.
    async fn exchange_callback(
        &self,
        provider: &ExternalAuthProviderConfig,
        callback: ExternalAuthCallback,
    ) -> Result<ExternalAuthProfile>;

    /// Performs configuration/discovery checks suitable for admin validation.
    async fn test_provider(
        &self,
        provider: &ExternalAuthProviderConfig,
    ) -> Result<ExternalAuthProviderTestResult>;
}
