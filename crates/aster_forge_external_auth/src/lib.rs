//! Feature-gated external authentication provider drivers for Aster services.
//!
//! This crate contains the provider-neutral external authentication contract plus reusable
//! implementations for `OpenID` Connect, generic `OAuth2`, and selected fixed-endpoint providers. It
//! deliberately avoids application database models, account entities, and HTTP handler concerns:
//! product crates map their stored provider rows into [`ExternalAuthProviderConfig`] and map
//! [`ExternalAuthError`] into their own API error type. Built-in connectors are controlled by Cargo
//! features so each backend can compile only the providers it supports. The default feature set
//! enables `oidc` and generic `oauth2`; dedicated connectors such as `github`, `google`,
//! `microsoft`, and `qq` must be enabled explicitly.
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::unreachable,
        clippy::expect_used,
        clippy::panic,
        clippy::unimplemented,
        clippy::todo
    )
)]

pub mod driver;
mod error;
pub mod normalize;
pub mod providers;
pub mod registry;
pub mod types;

pub use driver::{
    ExternalAuthAuthorizationStart, ExternalAuthCallback, ExternalAuthProfile,
    ExternalAuthProviderConfig, ExternalAuthProviderDescriptor, ExternalAuthProviderDriver,
    ExternalAuthProviderTestCheck, ExternalAuthProviderTestResult,
};
pub use error::{ExternalAuthError, MapExternalAuthErr, Result};
pub use registry::{ExternalAuthProviderRegistry, default_registry};
pub use types::{
    EXTERNAL_AUTH_TYPE_STORAGE_LEN, ExternalAuthProtocol, ExternalAuthProviderKind,
    ExternalAuthProviderOptions, MicrosoftExternalAuthProviderOptions,
    parse_external_auth_provider_options, serialize_external_auth_provider_options,
};

#[cfg(any(feature = "oauth2", feature = "oidc"))]
pub(crate) const OUTBOUND_HTTP_USER_AGENT: &str =
    concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION"));

#[cfg(any(feature = "oauth2", feature = "oidc"))]
pub(crate) fn outbound_http_user_agent(provider: &driver::ExternalAuthProviderConfig) -> &str {
    provider
        .outbound_http_user_agent
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(OUTBOUND_HTTP_USER_AGENT)
}

/// The provider's own client when the product injected none: the fallback user agent, `timeout`,
/// and the only compiled TLS backend. With both TLS backends compiled in this is a configuration
/// error naming the fix; Forge never falls back to native TLS.
#[cfg(any(feature = "oauth2", feature = "oidc"))]
pub(crate) fn default_outbound_http_client(
    provider: &driver::ExternalAuthProviderConfig,
    timeout: std::time::Duration,
    purpose: &str,
) -> error::Result<aster_forge_http::HttpClient> {
    aster_forge_http::HttpClient::builder()
        .timeout(timeout)
        .user_agent(outbound_http_user_agent(provider))
        .build()
        .map_err(|error| match error {
            aster_forge_http::HttpClientBuildError::TlsBackendNotChosen => {
                error::ExternalAuthError::config_error(format!(
                    "{purpose}: both TLS backends are compiled in (rustls and native-tls) and the \
                     provider has no outbound_http_client; set \
                     ExternalAuthProviderConfig::outbound_http_client to a client built with \
                     HttpClientBuilder::tls_backend(TlsBackend::Rustls) or \
                     HttpClientBuilder::tls_backend(TlsBackend::Native) \
                     (aster_forge_utils::tls::TlsBackend)"
                ))
            }
            aster_forge_http::HttpClientBuildError::TlsBackendNotCompiled { backend } => {
                error::ExternalAuthError::config_error(format!(
                    "{purpose}: the outbound HTTP client chose the {backend} TLS backend, which \
                     aster_forge_http was built without; enable its `{backend}` feature"
                ))
            }
            other => error::ExternalAuthError::internal_error(format!("{purpose}: {other}")),
        })
}
