//! Runtime registry for feature-enabled external authentication provider drivers.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use super::driver::{
    ExternalAuthProviderConfig, ExternalAuthProviderDescriptor, ExternalAuthProviderDriver,
    ProviderEndpoint,
};
use super::kind::ExternalAuthProviderKind;
#[cfg(feature = "github")]
use crate::provider::github::GitHubProviderDriver;
#[cfg(feature = "google")]
use crate::provider::google::GoogleProviderDriver;
#[cfg(feature = "microsoft")]
use crate::provider::microsoft::MicrosoftProviderDriver;
#[cfg(feature = "oauth2")]
use crate::provider::oauth2::OAuth2ProviderDriver;
#[cfg(feature = "oidc")]
use crate::provider::oidc::OidcProviderDriver;
#[cfg(feature = "qq")]
use crate::provider::qq::QqProviderDriver;
use crate::{ExternalAuthError, Result};

/// Registry of external authentication provider drivers keyed by provider kind.
///
/// The registry is the shared capability boundary for application services. Callers can use it to
/// list descriptors for admin surfaces, gate stored provider configs before a login flow starts,
/// and retrieve the runtime driver for a validated provider. The registry deliberately does not
/// know how providers are stored in a product database; applications adapt their own rows into
/// [`ExternalAuthProviderConfig`] immediately before using this type.
///
/// A registry holds the drivers compiled into the crate through Cargo features
/// ([`Self::new`], or the process-wide [`default_registry`]). The provider kinds are a closed
/// set, so there is no extension point for new kinds; [`Self::register`] replaces the driver of a
/// kind, which is how a product's tests substitute a fake driver (#615).
pub struct ExternalAuthProviderRegistry {
    drivers: HashMap<ExternalAuthProviderKind, Arc<dyn ExternalAuthProviderDriver>>,
}

impl ExternalAuthProviderRegistry {
    /// Creates a registry populated with all feature-enabled built-in drivers.
    #[must_use]
    pub fn new() -> Self {
        #[cfg(not(any(
            feature = "oidc",
            feature = "oauth2",
            feature = "github",
            feature = "google",
            feature = "microsoft",
            feature = "qq"
        )))]
        let registry = Self {
            drivers: HashMap::new(),
        };
        #[cfg(any(
            feature = "oidc",
            feature = "oauth2",
            feature = "github",
            feature = "google",
            feature = "microsoft",
            feature = "qq"
        ))]
        let mut registry = Self {
            drivers: HashMap::new(),
        };
        #[cfg(feature = "oidc")]
        registry.register_builtin(OidcProviderDriver::new());
        #[cfg(feature = "oauth2")]
        registry.register_builtin(OAuth2ProviderDriver::new());
        #[cfg(feature = "github")]
        registry.register_builtin(GitHubProviderDriver::new());
        #[cfg(feature = "google")]
        registry.register_builtin(GoogleProviderDriver::new());
        #[cfg(feature = "microsoft")]
        registry.register_builtin(MicrosoftProviderDriver::new());
        #[cfg(feature = "qq")]
        registry.register_builtin(QqProviderDriver::new());
        registry
    }

    /// Registers `driver` for its provider kind, replacing the driver registered for it: how a
    /// product's tests substitute a fake driver. The driver must report a descriptor for the
    /// kind it registers.
    ///
    /// # Errors
    ///
    /// Returns [`ExternalAuthError::DriverDescriptorMismatch`] when the driver's descriptor names
    /// another kind, and [`ExternalAuthError::DriverRequiresUnsupportedEndpoint`] when it
    /// requires a manual endpoint while taking none; the registry is unchanged.
    pub fn register<D>(&mut self, driver: D) -> Result<()>
    where
        D: ExternalAuthProviderDriver + 'static,
    {
        let kind = driver.kind();
        Self::validate_driver_descriptor(kind, &driver.descriptor())?;
        self.drivers.insert(kind, Arc::new(driver));
        Ok(())
    }

    /// Iterates over registered provider kinds.
    pub fn supported_kinds(&self) -> impl Iterator<Item = ExternalAuthProviderKind> + '_ {
        self.drivers.keys().copied()
    }

    /// Returns whether a driver for `kind` is registered.
    #[must_use]
    pub fn contains(&self, kind: ExternalAuthProviderKind) -> bool {
        self.drivers.contains_key(&kind)
    }

    /// Returns registered provider descriptors sorted by provider kind.
    #[must_use]
    pub fn descriptors(&self) -> Vec<ExternalAuthProviderDescriptor> {
        let mut descriptors = self
            .drivers
            .values()
            .map(|driver| driver.descriptor())
            .collect::<Vec<_>>();
        descriptors.sort_by_key(|descriptor| descriptor.kind.as_str());
        descriptors
    }

    /// Returns the descriptor for a registered provider kind.
    ///
    /// # Errors
    ///
    /// Returns [`ExternalAuthError`] when the provider kind is unsupported or unregistered.
    pub fn descriptor_for(
        &self,
        kind: ExternalAuthProviderKind,
    ) -> Result<ExternalAuthProviderDescriptor> {
        Ok(self.get_driver(kind)?.descriptor())
    }

    /// Validates that a product-owned provider config matches a registered driver descriptor.
    ///
    /// This catches configuration drift before provider-specific network calls run. The method
    /// checks that the provider kind is enabled and that the stored protocol matches the driver's
    /// declared protocol. It returns the descriptor so callers can keep using the capability data
    /// without another registry lookup.
    ///
    /// # Errors
    ///
    /// Returns [`ExternalAuthError`] when the provider is unsupported or its config is invalid,
    /// and [`ExternalAuthError::Tls`] when an endpoint is `https` but `aster_forge_http` has no
    /// TLS backend (RFC 0003 rule 4), before any request.
    pub(crate) fn validate_provider_config(
        &self,
        provider: &ExternalAuthProviderConfig,
    ) -> Result<ExternalAuthProviderDescriptor> {
        let descriptor = self.descriptor_for(provider.provider_kind)?;
        if provider.protocol != descriptor.protocol {
            return Err(ExternalAuthError::ProtocolMismatch {
                kind: provider.provider_kind,
                configured: provider.protocol,
                expected: descriptor.protocol,
            });
        }
        #[cfg(any(feature = "oauth2", feature = "oidc"))]
        require_tls_for_https_endpoints(provider)?;
        Ok(descriptor)
    }

    /// Returns the registered driver for a provider config after validating the config boundary.
    ///
    /// Product services should prefer this method when starting authorization, exchanging a
    /// callback, or testing a provider because it applies the same registry-level gates for every
    /// flow.
    ///
    /// # Errors
    ///
    /// Returns [`ExternalAuthError`] when validation fails or no driver is registered.
    pub fn driver_for_provider(
        &self,
        provider: &ExternalAuthProviderConfig,
    ) -> Result<Arc<dyn ExternalAuthProviderDriver>> {
        self.validate_provider_config(provider)?;
        self.get_driver(provider.provider_kind)
    }

    /// Returns a registered driver by provider kind.
    ///
    /// # Errors
    ///
    /// Returns [`ExternalAuthError`] when no driver is registered for the provider kind.
    pub fn get_driver(
        &self,
        kind: ExternalAuthProviderKind,
    ) -> Result<Arc<dyn ExternalAuthProviderDriver>> {
        self.drivers
            .get(&kind)
            .cloned()
            .ok_or(ExternalAuthError::DriverNotRegistered { kind })
    }

    fn validate_driver_descriptor(
        kind: ExternalAuthProviderKind,
        descriptor: &ExternalAuthProviderDescriptor,
    ) -> Result<()> {
        if descriptor.kind != kind {
            return Err(ExternalAuthError::DriverDescriptorMismatch {
                kind,
                described: descriptor.kind,
            });
        }
        if !descriptor.manual_endpoint_configuration_supported {
            for (endpoint, required) in [
                (
                    ProviderEndpoint::Authorization,
                    descriptor.authorization_url_required,
                ),
                (ProviderEndpoint::Token, descriptor.token_url_required),
                (ProviderEndpoint::Userinfo, descriptor.userinfo_url_required),
            ] {
                if required {
                    return Err(ExternalAuthError::DriverRequiresUnsupportedEndpoint {
                        kind,
                        endpoint,
                    });
                }
            }
        }
        Ok(())
    }

    #[cfg(any(
        feature = "github",
        feature = "google",
        feature = "microsoft",
        feature = "oauth2",
        feature = "oidc",
        feature = "qq"
    ))]
    fn register_builtin<D>(&mut self, driver: D)
    where
        D: ExternalAuthProviderDriver + 'static,
    {
        let kind = driver.kind();
        self.drivers.insert(kind, Arc::new(driver));
    }
}

impl Default for ExternalAuthProviderRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// Every configured `https` endpoint (issuer, authorization, token, userinfo) needs a TLS backend
/// in `aster_forge_http`; without one the provider fails here instead of at its first request.
#[cfg(any(feature = "oauth2", feature = "oidc"))]
fn require_tls_for_https_endpoints(provider: &ExternalAuthProviderConfig) -> Result<()> {
    let https = [
        &provider.issuer_url,
        &provider.authorization_url,
        &provider.token_url,
        &provider.userinfo_url,
    ]
    .into_iter()
    .flatten()
    .any(|url| {
        url.trim_start()
            .get(..8)
            .is_some_and(|scheme| scheme.eq_ignore_ascii_case("https://"))
    });
    if https {
        aster_forge_http::require_tls("an https:// external auth provider endpoint")
            .map_err(ExternalAuthError::Tls)?;
    }
    Ok(())
}

/// Returns a process-wide default registry populated with feature-enabled drivers.
pub fn default_registry() -> &'static ExternalAuthProviderRegistry {
    static REGISTRY: OnceLock<ExternalAuthProviderRegistry> = OnceLock::new();
    REGISTRY.get_or_init(ExternalAuthProviderRegistry::new)
}

#[cfg(all(test, any(feature = "oauth2", feature = "oidc")))]
pub(crate) fn tests_for_transport_config() -> ExternalAuthProviderConfig {
    ExternalAuthProviderConfig {
        id: 1,
        key: "test-oidc".to_string(),
        provider_kind: ExternalAuthProviderKind::Oidc,
        protocol: crate::provider::ExternalAuthProtocol::Oidc,
        options: crate::provider::ExternalAuthProviderOptions::default(),
        issuer_url: Some("https://issuer.example.com".to_string()),
        authorization_url: None,
        token_url: None,
        userinfo_url: None,
        client_id: "client-id".to_string(),
        client_secret: Some("client-secret".to_string()),
        scopes: "openid email profile".to_string(),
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

#[cfg(test)]
mod tests;
