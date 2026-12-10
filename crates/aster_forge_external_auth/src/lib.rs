//! Feature-gated external authentication provider drivers for Aster services.
//!
//! This crate contains the provider-neutral external authentication contract plus reusable
//! implementations for `OpenID` Connect, generic `OAuth2`, and selected fixed-endpoint providers. It
//! deliberately avoids application database models, account entities, and HTTP handler concerns:
//! product crates map their stored provider rows into
//! [`ExternalAuthProviderConfig`](provider::ExternalAuthProviderConfig) and map
//! [`ExternalAuthError`] into their own API error type. Built-in connectors are controlled by Cargo
//! features so each backend can compile only the providers it supports. The default feature set
//! enables `oidc` and generic `oauth2`; dedicated connectors such as `github`, `google`,
//! `microsoft`, and `qq` must be enabled explicitly.
//!
//! The public paths are the domain modules: [`provider`] (kinds, options, the driver trait, the
//! registry, the normalization of settings, and the built-in drivers as its feature-gated
//! submodules `provider::{oidc, oauth2, github, google, microsoft, qq}`), [`flow`] (the values a
//! sign-in passes to and from a driver) and `store` (the tables, feature `store`).
//! The root keeps only the crate-wide error types.
//!
//! Features for the external auth tables (RFC 0001), owned by this crate under the domain
//! `com.astercosm.forge.external_auth`:
//!
//! - `store`: `store::ExternalIdentityStore` over `aster_forge_external_auth_identities` (which
//!   product account each external identity is linked to; reads and deletes), plus the
//!   crate-private login and pending flow tables of the sign-in kernel. Writes take
//!   `aster_forge_auth`'s `AuthTxn` lock-order witness. Runtime-only consumers enable this
//!   alone.
//! - `migrations` (implies `store`): the domain's Forge migration set `store::migrations()` and
//!   the legacy-table imports (`store::legacy`), for the component that runs the migrations.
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

mod error;
pub mod flow;
pub mod provider;
#[cfg(feature = "flows")]
pub mod sign_in;
#[cfg(feature = "store")]
pub mod store;
#[cfg(all(test, feature = "migrations"))]
mod testing;

pub use error::{
    ExternalAuthError, ExternalAuthFieldProblem, OAuth2ErrorCode, ProviderFailure,
    ProviderFailureClass, ProviderProblem, ProviderReply, ProviderStep, Result,
};

#[cfg(any(feature = "oauth2", feature = "oidc"))]
pub(crate) const OUTBOUND_HTTP_USER_AGENT: &str =
    concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION"));

#[cfg(any(feature = "oauth2", feature = "oidc"))]
pub(crate) fn outbound_http_user_agent(provider: &provider::ExternalAuthProviderConfig) -> &str {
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
    provider: &provider::ExternalAuthProviderConfig,
    timeout: std::time::Duration,
) -> error::Result<aster_forge_http::HttpClient> {
    aster_forge_http::HttpClient::builder()
        .timeout(timeout)
        .user_agent(outbound_http_user_agent(provider))
        .build()
        .map_err(error::ExternalAuthError::HttpClient)
}
