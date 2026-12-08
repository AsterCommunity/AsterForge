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
//!
//! Features for the external auth tables (RFC 0001), owned by this crate under the domain
//! `com.astercosm.forge.external_auth`:
//!
//! - `store`: [`ExternalIdentityStore`] over `aster_forge_external_auth_identities` (which
//!   product account each external identity is linked to; reads and deletes), plus the
//!   crate-private login and pending flow tables of the sign-in kernel. Writes take
//!   `aster_forge_auth`'s `AuthTxn` lock-order witness. Runtime-only consumers enable this
//!   alone.
//! - `migrations` (implies `store`): the domain's Forge migration set `migrations()` and the
//!   legacy-table imports (`legacy`), for the component that runs the migrations.
//!
//! Neither feature selects a database TLS backend: the product selects it once on
//! `aster_forge_db`.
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
#[cfg(feature = "migrations")]
mod migrations;
pub mod normalize;
pub mod providers;
pub mod registry;
#[cfg(feature = "store")]
mod store;
#[cfg(all(test, feature = "migrations"))]
mod test_database;
pub mod types;

pub use driver::{
    ExternalAuthAuthorizationStart, ExternalAuthCallback, ExternalAuthProfile,
    ExternalAuthProviderConfig, ExternalAuthProviderDescriptor, ExternalAuthProviderDriver,
    ExternalAuthProviderTestCheck, ExternalAuthProviderTestResult,
};
pub use error::{
    ExternalAuthError, ExternalAuthFieldProblem, OAuth2ErrorCode, ProviderFailure,
    ProviderFailureClass, ProviderProblem, ProviderReply, ProviderStep, Result,
};
#[cfg(feature = "migrations")]
pub use migrations::{legacy, migrations};
pub use registry::{ExternalAuthProviderRegistry, default_registry};
#[cfg(feature = "store")]
pub use store::{
    DOMAIN, ExternalAuthField, ExternalAuthStoreError, ExternalIdentity, ExternalIdentityStore,
    IdentityCursor, IdentityId, IdentityNamespace, IdentityPage, IdentitySubject,
    MAX_IDENTITY_PAGE, ProviderId,
};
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
/// and the TLS backend the product compiled into `aster_forge_http` (this crate never chooses one).
#[cfg(any(feature = "oauth2", feature = "oidc"))]
pub(crate) fn default_outbound_http_client(
    provider: &driver::ExternalAuthProviderConfig,
    timeout: std::time::Duration,
) -> error::Result<aster_forge_http::HttpClient> {
    aster_forge_http::HttpClient::builder()
        .timeout(timeout)
        .user_agent(outbound_http_user_agent(provider))
        .build()
        .map_err(error::ExternalAuthError::HttpClient)
}
