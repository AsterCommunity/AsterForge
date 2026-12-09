//! Runtime registry for feature-enabled external authentication provider drivers.
//!
//! The default registry registers only drivers compiled into the crate through Cargo features.
//! Applications can create their own registry and call [`ExternalAuthProviderRegistry::add`] to
//! append product or plugin-provided drivers without replacing built-ins. Tests and advanced
//! application code can still call [`ExternalAuthProviderRegistry::register`] when intentional
//! replacement is required.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use super::driver::{
    ExternalAuthProviderConfig, ExternalAuthProviderDescriptor, ExternalAuthProviderDriver,
};
use super::kind::ExternalAuthProviderKind;
#[cfg(feature = "github")]
use crate::providers::github::GitHubProviderDriver;
#[cfg(feature = "google")]
use crate::providers::google::GoogleProviderDriver;
#[cfg(feature = "microsoft")]
use crate::providers::microsoft::MicrosoftProviderDriver;
#[cfg(feature = "oauth2")]
use crate::providers::oauth2::OAuth2ProviderDriver;
#[cfg(feature = "oidc")]
use crate::providers::oidc::OidcProviderDriver;
#[cfg(feature = "qq")]
use crate::providers::qq::QqProviderDriver;
use crate::{ExternalAuthError, Result};

/// Registry of external authentication provider drivers keyed by provider kind.
///
/// The registry is the shared capability boundary for application services. Callers can use it to
/// list descriptors for admin surfaces, gate stored provider configs before a login flow starts,
/// and retrieve the runtime driver for a validated provider. The registry deliberately does not
/// know how providers are stored in a product database; applications adapt their own rows into
/// [`ExternalAuthProviderConfig`] immediately before using this type.
pub struct ExternalAuthProviderRegistry {
    drivers: HashMap<ExternalAuthProviderKind, Arc<dyn ExternalAuthProviderDriver>>,
}

impl ExternalAuthProviderRegistry {
    /// Creates an empty registry with no built-in provider drivers.
    ///
    /// This is useful for applications that want a fully explicit provider list, tests that need
    /// deterministic registration behavior across Cargo feature sets, or plugin hosts that build a
    /// registry from externally supplied drivers.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            drivers: HashMap::new(),
        }
    }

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
        let registry = Self::empty();
        #[cfg(any(
            feature = "oidc",
            feature = "oauth2",
            feature = "github",
            feature = "google",
            feature = "microsoft",
            feature = "qq"
        ))]
        let mut registry = Self::empty();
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

    /// Creates a built-in registry and lets an external system append registrations.
    ///
    /// This is the intended integration point for application-level extension systems: the caller
    /// receives a mutable registry, calls [`ExternalAuthProviderRegistry::add`] for each external
    /// driver it wants to expose, and returns any setup error. Built-in drivers are registered
    /// before the callback runs, so external systems cannot accidentally replace them through the
    /// non-replacing add API.
    ///
    /// # Errors
    ///
    /// Returns [`ExternalAuthError`] when an external registration callback fails.
    pub fn with_external_registrations<F>(configure: F) -> Result<Self>
    where
        F: FnOnce(&mut Self) -> Result<()>,
    {
        let mut registry = Self::new();
        configure(&mut registry)?;
        Ok(registry)
    }

    /// Adds a driver if its provider kind is not already registered.
    ///
    /// Use this for product-specific or plugin-provided drivers. Duplicate provider kinds return a
    /// configuration error instead of replacing the existing driver, which keeps built-in behavior
    /// stable when external systems are enabled.
    ///
    /// # Errors
    ///
    /// Returns [`ExternalAuthError`] when the provider kind is already present in the builder.
    pub fn add<D>(&mut self, driver: D) -> Result<()>
    where
        D: ExternalAuthProviderDriver + 'static,
    {
        self.add_arc(Arc::new(driver))
    }

    /// Adds an already shared driver if its provider kind is not already registered.
    ///
    /// # Errors
    ///
    /// Returns [`ExternalAuthError`] when the provider kind is already present in the builder.
    pub fn add_arc(&mut self, driver: Arc<dyn ExternalAuthProviderDriver>) -> Result<()> {
        let kind = driver.kind();
        Self::validate_driver_descriptor(kind, &driver.descriptor())?;
        if self.drivers.contains_key(&kind) {
            return Err(ExternalAuthError::DriverAlreadyRegistered { kind });
        }
        self.drivers.insert(kind, driver);
        Ok(())
    }

    /// Registers or replaces a driver for its provider kind.
    ///
    /// Use this only when replacement is intentional, such as tests or product-level overrides.
    /// The driver must still report a descriptor for the same provider kind that it registers.
    ///
    /// # Errors
    ///
    /// Returns [`ExternalAuthError`] when the provider kind is already registered.
    pub fn register<D>(&mut self, driver: D) -> Result<()>
    where
        D: ExternalAuthProviderDriver + 'static,
    {
        self.register_arc(Arc::new(driver))
    }

    /// Registers or replaces an already shared driver for its provider kind.
    ///
    /// # Errors
    ///
    /// Returns [`ExternalAuthError`] when the provider kind is already registered.
    pub fn register_arc(&mut self, driver: Arc<dyn ExternalAuthProviderDriver>) -> Result<()> {
        let kind = driver.kind();
        Self::validate_driver_descriptor(kind, &driver.descriptor())?;
        self.drivers.insert(kind, driver);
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

    /// Ensures that a provider kind is enabled in this registry.
    ///
    /// This is useful for service-layer guards that need to reject disabled provider kinds without
    /// constructing a login flow or exposing the underlying driver.
    ///
    /// # Errors
    ///
    /// Returns [`ExternalAuthError`] when the provider kind is not available.
    pub fn ensure_provider_supported(&self, kind: ExternalAuthProviderKind) -> Result<()> {
        if self.contains(kind) {
            return Ok(());
        }
        Err(ExternalAuthError::DriverNotRegistered { kind })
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
    pub fn validate_provider_config(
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

    /// Returns the OIDC driver from this registry.
    ///
    /// # Errors
    ///
    /// Returns [`ExternalAuthError`] when the OIDC driver is not enabled or registered.
    pub fn oidc(&self) -> Result<Arc<dyn ExternalAuthProviderDriver>> {
        self.get_driver(ExternalAuthProviderKind::Oidc)
    }

    fn validate_driver_descriptor(
        kind: ExternalAuthProviderKind,
        descriptor: &ExternalAuthProviderDescriptor,
    ) -> Result<()> {
        if descriptor.kind == kind {
            return Ok(());
        }
        Err(ExternalAuthError::DriverDescriptorMismatch {
            kind,
            described: descriptor.kind,
        })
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
