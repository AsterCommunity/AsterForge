//! Google `OpenID` Connect provider driver.
//!
//! Google sign-in is implemented as a fixed-issuer wrapper around the generic OIDC driver. The
//! wrapper prevents manual endpoint drift; mock servers exercise the generic OIDC driver.

use aster_forge_oauth::oidc::{ExactIssuer, IssuerPolicy, OidcRuntime};
use aster_forge_utils::time::TimeSource;
use async_trait::async_trait;
use std::sync::Arc;

use crate::provider::{ExternalAuthProtocol, ExternalAuthProviderKind};
use crate::{ProviderProblem, Result};
use crate::{
    flow::{ExternalAuthAuthorizationStart, ExternalAuthCallback, ExternalAuthProfile},
    provider::{
        ExternalAuthProviderConfig, ExternalAuthProviderDescriptor, ExternalAuthProviderDriver,
        ExternalAuthProviderTestResult,
    },
};

use super::endpoint::{ErrorReply, rfc_problem};
use super::oidc::{OidcProviderDriver, default_runtime, exchange_profile};

/// Google Accounts OIDC issuer advertised by the discovery document.
const GOOGLE_ISSUER_URL: &str = "https://accounts.google.com";
/// Minimal Google sign-in scopes. Google API / Drive access belongs to a
/// separate OAuth authorization feature and should not be added here.
const GOOGLE_DEFAULT_SCOPES: &str = "openid profile email";

/// Dedicated Google sign-in provider backed by the generic OIDC driver.
pub struct GoogleProviderDriver;

impl Default for GoogleProviderDriver {
    fn default() -> Self {
        Self::new()
    }
}

impl GoogleProviderDriver {
    /// Creates a Google provider driver with the fixed Google Accounts issuer.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    /// Creates a Google driver over the product's shared time source.
    #[must_use]
    pub fn new_with_time_source(
        time_source: Arc<dyn TimeSource>,
    ) -> impl ExternalAuthProviderDriver + 'static {
        ConfiguredGoogleProviderDriver::new(Arc::new(OidcRuntime::new(time_source)))
    }

    /// Creates a Google driver sharing protocol runtime state.
    #[must_use]
    pub(crate) fn with_runtime(runtime: Arc<OidcRuntime>) -> ConfiguredGoogleProviderDriver {
        ConfiguredGoogleProviderDriver::new(runtime)
    }
}

pub(crate) struct ConfiguredGoogleProviderDriver {
    runtime: Arc<OidcRuntime>,
}

impl ConfiguredGoogleProviderDriver {
    fn new(runtime: Arc<OidcRuntime>) -> Self {
        Self { runtime }
    }
}

#[async_trait]
impl ExternalAuthProviderDriver for GoogleProviderDriver {
    fn kind(&self) -> ExternalAuthProviderKind {
        ConfiguredGoogleProviderDriver::new(default_runtime()).kind()
    }

    fn descriptor(&self) -> ExternalAuthProviderDescriptor {
        ConfiguredGoogleProviderDriver::new(default_runtime()).descriptor()
    }

    async fn start_authorization(
        &self,
        provider: &ExternalAuthProviderConfig,
        redirect_uri: &str,
    ) -> Result<ExternalAuthAuthorizationStart> {
        ConfiguredGoogleProviderDriver::new(default_runtime())
            .start_authorization(provider, redirect_uri)
            .await
    }

    async fn exchange_callback(
        &self,
        provider: &ExternalAuthProviderConfig,
        callback: ExternalAuthCallback,
    ) -> Result<ExternalAuthProfile> {
        ConfiguredGoogleProviderDriver::new(default_runtime())
            .exchange_callback(provider, callback)
            .await
    }

    async fn test_provider(
        &self,
        provider: &ExternalAuthProviderConfig,
    ) -> Result<ExternalAuthProviderTestResult> {
        ConfiguredGoogleProviderDriver::new(default_runtime())
            .test_provider(provider)
            .await
    }
}

#[async_trait]
impl ExternalAuthProviderDriver for ConfiguredGoogleProviderDriver {
    fn kind(&self) -> ExternalAuthProviderKind {
        ExternalAuthProviderKind::Google
    }

    fn descriptor(&self) -> ExternalAuthProviderDescriptor {
        ExternalAuthProviderDescriptor {
            kind: ExternalAuthProviderKind::Google,
            protocol: ExternalAuthProtocol::Oidc,
            display_name: "Google",
            description: "Google OpenID Connect sign-in with fixed issuer and standard email_verified semantics.",
            default_scopes: GOOGLE_DEFAULT_SCOPES,
            issuer_url_required: false,
            manual_endpoint_configuration_supported: false,
            authorization_url_required: false,
            token_url_required: false,
            userinfo_url_required: false,
            supports_discovery: true,
            supports_pkce: true,
            supports_email_verified_claim: true,
        }
    }

    async fn start_authorization(
        &self,
        provider: &ExternalAuthProviderConfig,
        redirect_uri: &str,
    ) -> Result<ExternalAuthAuthorizationStart> {
        OidcProviderDriver::with_runtime(Arc::clone(&self.runtime))
            .start_authorization(&google_oidc_config(provider), redirect_uri)
            .await
    }

    async fn exchange_callback(
        &self,
        provider: &ExternalAuthProviderConfig,
        callback: ExternalAuthCallback,
    ) -> Result<ExternalAuthProfile> {
        exchange_google_with_runtime(
            &google_oidc_config(provider),
            callback,
            Arc::clone(&self.runtime),
        )
        .await
    }

    async fn test_provider(
        &self,
        provider: &ExternalAuthProviderConfig,
    ) -> Result<ExternalAuthProviderTestResult> {
        let mut result = OidcProviderDriver::with_runtime(Arc::clone(&self.runtime))
            .test_provider(&google_oidc_config(provider))
            .await?;
        result.provider = self.descriptor().display_name.to_string();
        Ok(result)
    }
}

/// The sign-in against `provider`, already set to Google's issuer.
pub(super) async fn exchange_google_with_runtime(
    provider: &ExternalAuthProviderConfig,
    callback: ExternalAuthCallback,
    runtime: Arc<OidcRuntime>,
) -> Result<ExternalAuthProfile> {
    let policy: Arc<dyn IssuerPolicy> = Arc::new(ExactIssuer);
    exchange_profile(provider, callback, google_problem, runtime, policy, None).await
}

/// How Google's replies read. Google answers a web client's exchange without a client secret with
/// `invalid_request`, for every user. The setting stays optional (Google's mobile client types
/// have no secret), so the reply, not the validation, says that the configuration is wrong. A
/// client without a secret is one the OIDC driver sends none for: an empty one counts as absent.
fn google_problem(reply: &ErrorReply<'_>) -> ProviderProblem {
    const MISSING_SECRET: &str = "invalid_request";
    let has_secret = reply
        .provider
        .client_secret
        .as_deref()
        .is_some_and(|secret| !secret.is_empty());
    if !has_secret && reply.error == Some(MISSING_SECRET) {
        return reply.misconfigured(Some(MISSING_SECRET));
    }
    rfc_problem(reply)
}

/// Applies the fixed Google production issuer and claims preset.
fn google_oidc_config(provider: &ExternalAuthProviderConfig) -> ExternalAuthProviderConfig {
    let mut provider = provider.clone();
    provider.provider_kind = ExternalAuthProviderKind::Google;
    provider.protocol = ExternalAuthProtocol::Oidc;
    provider.issuer_url = Some(GOOGLE_ISSUER_URL.to_owned());
    provider.authorization_url = None;
    provider.token_url = None;
    provider.userinfo_url = None;
    provider.scopes = if provider.scopes.trim().is_empty() {
        GOOGLE_DEFAULT_SCOPES.to_string()
    } else {
        provider.scopes.trim().to_string()
    };
    provider.subject_claim = provider.subject_claim.or_else(|| Some("sub".to_string()));
    provider.display_name_claim = provider
        .display_name_claim
        .or_else(|| Some("name".to_string()));
    provider.email_claim = provider.email_claim.or_else(|| Some("email".to_string()));
    provider.email_verified_claim = provider
        .email_verified_claim
        .or_else(|| Some("email_verified".to_string()));
    provider.avatar_url_claim = provider
        .avatar_url_claim
        .or_else(|| Some("picture".to_string()));
    provider
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider() -> ExternalAuthProviderConfig {
        ExternalAuthProviderConfig {
            id: 1,
            key: "google".to_string(),
            provider_kind: ExternalAuthProviderKind::Google,
            protocol: ExternalAuthProtocol::Oidc,
            options: crate::provider::ExternalAuthProviderOptions::default(),
            issuer_url: None,
            authorization_url: Some("https://ignored.example.com/auth".to_string()),
            token_url: Some("https://ignored.example.com/token".to_string()),
            userinfo_url: Some("https://ignored.example.com/userinfo".to_string()),
            client_id: "client-id".to_string(),
            client_secret: Some("secret".to_string()),
            scopes: String::new(),
            subject_claim: None,
            username_claim: None,
            display_name_claim: None,
            email_claim: None,
            email_verified_claim: None,
            groups_claim: None,
            avatar_url_claim: None,
            outbound_http_user_agent: None,
            #[cfg(any(feature = "oauth2", feature = "oidc"))]
            outbound_http_client: None,
        }
    }

    #[test]
    fn google_config_uses_fixed_defaults_and_claims() {
        let config = google_oidc_config(&provider());

        assert_eq!(config.provider_kind, ExternalAuthProviderKind::Google);
        assert_eq!(config.protocol, ExternalAuthProtocol::Oidc);
        assert_eq!(config.issuer_url.as_deref(), Some(GOOGLE_ISSUER_URL));
        assert_eq!(config.authorization_url, None);
        assert_eq!(config.token_url, None);
        assert_eq!(config.userinfo_url, None);
        assert_eq!(config.scopes, GOOGLE_DEFAULT_SCOPES);
        assert_eq!(config.subject_claim.as_deref(), Some("sub"));
        assert_eq!(config.display_name_claim.as_deref(), Some("name"));
        assert_eq!(config.email_claim.as_deref(), Some("email"));
        assert_eq!(
            config.email_verified_claim.as_deref(),
            Some("email_verified")
        );
        assert_eq!(config.avatar_url_claim.as_deref(), Some("picture"));
    }

    #[test]
    fn google_config_ignores_loopback_issuer_override() {
        let mut provider = provider();
        provider.issuer_url = Some("http://127.0.0.1:3000".to_string());

        let config = google_oidc_config(&provider);

        assert_eq!(config.issuer_url.as_deref(), Some(GOOGLE_ISSUER_URL));
    }
    #[test]
    fn dedicated_provider_never_preserves_untrusted_destinations() {
        let mut provider = provider();
        provider.issuer_url = Some("https://attacker.invalid/issuer".into());
        provider.authorization_url = Some("https://attacker.invalid/auth".into());
        provider.token_url = Some("https://attacker.invalid/token".into());
        provider.userinfo_url = Some("https://attacker.invalid/user".into());
        let config = google_oidc_config(&provider);
        assert_eq!(config.issuer_url.as_deref(), Some(GOOGLE_ISSUER_URL));
    }
}
