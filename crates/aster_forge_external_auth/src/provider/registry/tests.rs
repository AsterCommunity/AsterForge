use super::*;
use crate::{
    flow::{ExternalAuthAuthorizationStart, ExternalAuthCallback, ExternalAuthProfile},
    provider::{ExternalAuthProviderConfig, ExternalAuthProviderTestResult},
};
use async_trait::async_trait;

#[derive(Default)]
struct TestOidcDriver;

#[async_trait]
impl ExternalAuthProviderDriver for TestOidcDriver {
    fn kind(&self) -> ExternalAuthProviderKind {
        ExternalAuthProviderKind::Oidc
    }

    fn descriptor(&self) -> ExternalAuthProviderDescriptor {
        ExternalAuthProviderDescriptor {
            kind: ExternalAuthProviderKind::Oidc,
            protocol: crate::provider::ExternalAuthProtocol::Oidc,
            display_name: "Test OIDC",
            description: "Test OIDC driver",
            default_scopes: "openid email profile",
            issuer_url_required: true,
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
        _provider: &ExternalAuthProviderConfig,
        _redirect_uri: &str,
    ) -> Result<ExternalAuthAuthorizationStart> {
        unreachable!("registry tests only inspect driver registration")
    }

    async fn exchange_callback(
        &self,
        _provider: &ExternalAuthProviderConfig,
        _callback: ExternalAuthCallback,
    ) -> Result<ExternalAuthProfile> {
        unreachable!("registry tests only inspect driver registration")
    }

    async fn test_provider(
        &self,
        _provider: &ExternalAuthProviderConfig,
    ) -> Result<ExternalAuthProviderTestResult> {
        unreachable!("registry tests only inspect driver registration")
    }
}

#[derive(Default)]
struct MismatchedDescriptorDriver;

#[async_trait]
impl ExternalAuthProviderDriver for MismatchedDescriptorDriver {
    fn kind(&self) -> ExternalAuthProviderKind {
        ExternalAuthProviderKind::Oidc
    }

    fn descriptor(&self) -> ExternalAuthProviderDescriptor {
        ExternalAuthProviderDescriptor {
            kind: ExternalAuthProviderKind::GenericOAuth2,
            protocol: crate::provider::ExternalAuthProtocol::OAuth2,
            display_name: "Mismatched driver",
            description: "Driver with inconsistent registry metadata",
            default_scopes: "email",
            issuer_url_required: false,
            manual_endpoint_configuration_supported: true,
            authorization_url_required: true,
            token_url_required: true,
            userinfo_url_required: true,
            supports_discovery: false,
            supports_pkce: true,
            supports_email_verified_claim: false,
        }
    }

    async fn start_authorization(
        &self,
        _provider: &ExternalAuthProviderConfig,
        _redirect_uri: &str,
    ) -> Result<ExternalAuthAuthorizationStart> {
        unreachable!("registry tests only inspect driver registration")
    }

    async fn exchange_callback(
        &self,
        _provider: &ExternalAuthProviderConfig,
        _callback: ExternalAuthCallback,
    ) -> Result<ExternalAuthProfile> {
        unreachable!("registry tests only inspect driver registration")
    }

    async fn test_provider(
        &self,
        _provider: &ExternalAuthProviderConfig,
    ) -> Result<ExternalAuthProviderTestResult> {
        unreachable!("registry tests only inspect driver registration")
    }
}

fn oidc_provider_config() -> ExternalAuthProviderConfig {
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

#[cfg(feature = "oidc")]
#[test]
fn registry_returns_oidc_driver_by_kind() {
    let registry = ExternalAuthProviderRegistry::new();
    let driver = registry
        .get_driver(ExternalAuthProviderKind::Oidc)
        .expect("OIDC driver should be registered");

    assert_eq!(driver.kind(), ExternalAuthProviderKind::Oidc);
}

#[test]
fn registry_allows_driver_replacement_by_kind() {
    let mut registry = ExternalAuthProviderRegistry::new();
    registry
        .register(TestOidcDriver)
        .expect("replacement driver should register");

    assert!(registry.contains(ExternalAuthProviderKind::Oidc));
    #[cfg(feature = "oauth2")]
    assert!(registry.contains(ExternalAuthProviderKind::GenericOAuth2));
    #[cfg(feature = "github")]
    assert!(registry.contains(ExternalAuthProviderKind::GitHub));
    #[cfg(feature = "google")]
    assert!(registry.contains(ExternalAuthProviderKind::Google));
    #[cfg(feature = "microsoft")]
    assert!(registry.contains(ExternalAuthProviderKind::Microsoft));
    #[cfg(feature = "qq")]
    assert!(registry.contains(ExternalAuthProviderKind::Qq));
}

#[test]
fn registry_register_rejects_driver_descriptor_kind_mismatch() {
    let mut registry = ExternalAuthProviderRegistry {
        drivers: HashMap::new(),
    };

    let error = registry
        .register(MismatchedDescriptorDriver)
        .expect_err("mismatched descriptor should fail");

    assert!(
        matches!(
            error,
            ExternalAuthError::DriverDescriptorMismatch {
                kind: ExternalAuthProviderKind::Oidc,
                described: ExternalAuthProviderKind::GenericOAuth2,
            }
        ),
        "{error:?}"
    );
    assert!(!registry.contains(ExternalAuthProviderKind::Oidc));
}

#[test]
fn registry_descriptor_for_returns_registered_descriptor() {
    let mut registry = ExternalAuthProviderRegistry {
        drivers: HashMap::new(),
    };
    registry
        .register(TestOidcDriver)
        .expect("test driver should register");

    let descriptor = registry
        .descriptor_for(ExternalAuthProviderKind::Oidc)
        .expect("descriptor should exist");

    assert_eq!(descriptor.kind, ExternalAuthProviderKind::Oidc);
    assert_eq!(
        descriptor.protocol,
        crate::provider::ExternalAuthProtocol::Oidc
    );
}

#[test]
fn registry_validate_provider_config_rejects_protocol_mismatch() {
    let mut registry = ExternalAuthProviderRegistry {
        drivers: HashMap::new(),
    };
    registry
        .register(TestOidcDriver)
        .expect("test driver should register");
    let mut provider = oidc_provider_config();
    provider.protocol = crate::provider::ExternalAuthProtocol::OAuth2;

    let error = registry
        .validate_provider_config(&provider)
        .expect_err("protocol mismatch should fail");

    assert!(
        matches!(
            error,
            ExternalAuthError::ProtocolMismatch {
                kind: ExternalAuthProviderKind::Oidc,
                configured: crate::provider::ExternalAuthProtocol::OAuth2,
                expected: crate::provider::ExternalAuthProtocol::Oidc,
            }
        ),
        "{error:?}"
    );
}

// Only the HTTP drivers (`oauth2`, `oidc`) check TLS for https endpoints.
#[cfg(any(feature = "oauth2", feature = "oidc"))]
#[test]
fn registry_driver_for_provider_returns_validated_driver() {
    let mut registry = ExternalAuthProviderRegistry {
        drivers: HashMap::new(),
    };
    registry
        .register(TestOidcDriver)
        .expect("test driver should register");
    let provider = oidc_provider_config();

    // The config's issuer is https: it resolves only with an HTTP TLS backend.
    match aster_forge_http::require_tls("an https:// external auth provider endpoint") {
        Ok(()) => {
            let driver = registry
                .driver_for_provider(&provider)
                .expect("valid provider should resolve driver");
            assert_eq!(driver.kind(), ExternalAuthProviderKind::Oidc);
        }
        Err(missing) => {
            let error = registry
                .driver_for_provider(&provider)
                .err()
                .expect("no TLS backend");
            assert!(matches!(error, ExternalAuthError::Tls(found) if found == missing));
        }
    }
}

/// An https endpoint needs an HTTP TLS backend, checked at the config boundary before any
/// request; http (loopback) endpoints need none. Which branch runs depends on the build.
#[cfg(any(feature = "oauth2", feature = "oidc"))]
#[test]
fn registry_validate_provider_config_requires_tls_for_https_endpoints() {
    let mut registry = ExternalAuthProviderRegistry {
        drivers: HashMap::new(),
    };
    registry
        .register(TestOidcDriver)
        .expect("test driver should register");
    let mut provider = oidc_provider_config();
    provider.issuer_url = Some("HTTPS://issuer.example.com".to_string());
    let result = registry.validate_provider_config(&provider);
    match aster_forge_http::require_tls("an https:// external auth provider endpoint") {
        Ok(()) => assert!(result.is_ok()),
        Err(missing) => {
            let error = result.expect_err("no TLS backend");
            assert!(matches!(error, ExternalAuthError::Tls(found) if found == missing));
            assert_eq!(
                error.to_string(),
                "the external auth provider requires TLS, which this build lacks"
            );
        }
    }
    provider.issuer_url = Some("http://127.0.0.1:8080".to_string());
    assert!(registry.validate_provider_config(&provider).is_ok());
}

#[test]
fn default_registry_is_singleton() {
    let first = std::ptr::from_ref::<ExternalAuthProviderRegistry>(default_registry());
    let second = std::ptr::from_ref::<ExternalAuthProviderRegistry>(default_registry());

    assert_eq!(first, second);
}

#[test]
fn descriptor_requirement_follows_the_descriptor_flags() {
    use crate::provider::{ProviderEndpoint, normalize::EndpointRequirement};

    let discovered = TestOidcDriver.descriptor();
    assert_eq!(
        discovered.requirement(ProviderEndpoint::Issuer),
        EndpointRequirement::Required
    );
    for endpoint in [
        ProviderEndpoint::Authorization,
        ProviderEndpoint::Token,
        ProviderEndpoint::Userinfo,
    ] {
        assert_eq!(
            discovered.requirement(endpoint),
            EndpointRequirement::Unsupported
        );
    }

    let manual = ExternalAuthProviderDescriptor {
        issuer_url_required: false,
        manual_endpoint_configuration_supported: true,
        authorization_url_required: true,
        token_url_required: true,
        userinfo_url_required: false,
        ..TestOidcDriver.descriptor()
    };
    assert_eq!(
        manual.requirement(ProviderEndpoint::Issuer),
        EndpointRequirement::Optional
    );
    assert_eq!(
        manual.requirement(ProviderEndpoint::Authorization),
        EndpointRequirement::Required
    );
    assert_eq!(
        manual.requirement(ProviderEndpoint::Token),
        EndpointRequirement::Required
    );
    assert_eq!(
        manual.requirement(ProviderEndpoint::Userinfo),
        EndpointRequirement::Optional
    );

    let closed = ExternalAuthProviderDescriptor {
        manual_endpoint_configuration_supported: false,
        ..manual
    };
    assert_eq!(
        closed.requirement(ProviderEndpoint::Issuer),
        EndpointRequirement::Optional,
        "an issuer is never refused"
    );
}

/// A driver whose descriptor is whatever the test gives it.
struct DescribedDriver(ExternalAuthProviderDescriptor);

#[async_trait]
impl ExternalAuthProviderDriver for DescribedDriver {
    fn kind(&self) -> ExternalAuthProviderKind {
        self.0.kind
    }

    fn descriptor(&self) -> ExternalAuthProviderDescriptor {
        self.0.clone()
    }

    async fn start_authorization(
        &self,
        _provider: &ExternalAuthProviderConfig,
        _redirect_uri: &str,
    ) -> Result<ExternalAuthAuthorizationStart> {
        unreachable!("registry tests only inspect driver registration")
    }

    async fn exchange_callback(
        &self,
        _provider: &ExternalAuthProviderConfig,
        _callback: ExternalAuthCallback,
    ) -> Result<ExternalAuthProfile> {
        unreachable!("registry tests only inspect driver registration")
    }

    async fn test_provider(
        &self,
        _provider: &ExternalAuthProviderConfig,
    ) -> Result<ExternalAuthProviderTestResult> {
        unreachable!("registry tests only inspect driver registration")
    }
}

/// A descriptor that requires a manual endpoint but takes none is refused at registration,
/// naming the endpoint, and the registry is unchanged; the same requirement with manual
/// endpoints taken registers.
#[test]
fn registry_refuses_a_required_endpoint_that_cannot_be_set() {
    use crate::provider::ProviderEndpoint;

    let closed = ExternalAuthProviderDescriptor {
        manual_endpoint_configuration_supported: false,
        authorization_url_required: false,
        token_url_required: false,
        userinfo_url_required: false,
        ..TestOidcDriver.descriptor()
    };
    for endpoint in [
        ProviderEndpoint::Authorization,
        ProviderEndpoint::Token,
        ProviderEndpoint::Userinfo,
    ] {
        let mut descriptor = closed.clone();
        match endpoint {
            ProviderEndpoint::Authorization => descriptor.authorization_url_required = true,
            ProviderEndpoint::Token => descriptor.token_url_required = true,
            ProviderEndpoint::Userinfo => descriptor.userinfo_url_required = true,
            ProviderEndpoint::Issuer => unreachable!("not a manual endpoint"),
        }
        let mut registry = ExternalAuthProviderRegistry {
            drivers: HashMap::new(),
        };
        let error = registry
            .register(DescribedDriver(descriptor.clone()))
            .expect_err("a required endpoint nobody can set");
        assert!(
            matches!(
                error,
                ExternalAuthError::DriverRequiresUnsupportedEndpoint {
                    kind: ExternalAuthProviderKind::Oidc,
                    endpoint: refused,
                } if refused == endpoint
            ),
            "{error:?}"
        );
        assert_eq!(
            error.to_string(),
            format!(
                "the external auth provider driver for oidc requires {} but takes no manual \
                 endpoints",
                endpoint.field()
            )
        );
        assert!(!registry.contains(ExternalAuthProviderKind::Oidc));

        descriptor.manual_endpoint_configuration_supported = true;
        registry
            .register(DescribedDriver(descriptor))
            .expect("settable, so it can be required");
    }
}

/// Every built-in descriptor passes the registration check.
#[test]
fn every_builtin_descriptor_is_consistent() {
    for descriptor in default_registry().descriptors() {
        ExternalAuthProviderRegistry::validate_driver_descriptor(descriptor.kind, &descriptor)
            .unwrap_or_else(|error| panic!("{:?}: {error}", descriptor.kind));
    }
}
