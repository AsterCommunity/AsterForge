//! Redis client construction for Aster services, and the one place that selects Redis TLS.
//!
//! Cargo unifies every crate's features onto the single `redis` crate, so a TLS backend chosen
//! in `aster_forge_cache`, another in `aster_forge_events` and a third in `aster_forge_config`
//! would silently merge, and redis-rs would pick one of them. This crate owns that choice, the
//! way `aster_forge_db` owns the database one (RFC 0001, #166):
//!
//! - `rustls` (default) or `native-tls` selects the backend. Enabling both is a compile error:
//!   redis-rs cannot choose per connection and would silently use rustls.
//! - Neither is allowed. An endpoint that requires TLS (`rediss://`, `valkeys://`) then fails at
//!   construction with [`RedisClientError::TlsBackendNotCompiled`], which names the features.
//! - `aster_forge_cache`, `aster_forge_events` and `aster_forge_config` depend on this crate with
//!   `default-features = false` and select no TLS themselves; the product selects it here.
//!
//! The crate also owns what those crates used to repeat: turning a [`RedisEndpoint`] (a complete
//! URL, or a base URL plus raw credentials) into a [`redis::Client`], and building a
//! [`ConnectionManager`] with explicit timeouts and reconnect limits ([`RedisConnectionPolicy`]).
//! Errors never contain the URL or the credentials.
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

// redis-rs silently prefers rustls when both TLS integrations are compiled in, so "both" would
// leave the backend to whichever dependency edge enabled the second one (#166).
#[cfg(all(feature = "rustls", feature = "native-tls"))]
compile_error!(
    "aster_forge_redis: features `rustls` and `native-tls` select the Redis TLS backend and are \
     mutually exclusive; enable exactly one (`native-tls` needs `default-features = false`), and \
     find the edge that enabled the other with `cargo tree -e features -i aster_forge_redis`"
);

use std::time::Duration;

pub use redis;
pub use redis::aio::ConnectionManager;

/// The Redis TLS backend compiled into this build.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RedisTlsBackend {
    /// rustls (feature `rustls`).
    Rustls,
    /// The platform's native TLS (feature `native-tls`).
    NativeTls,
}

/// The TLS backend this build uses for `rediss://` endpoints, or `None` when none is compiled.
#[must_use]
pub const fn tls_backend() -> Option<RedisTlsBackend> {
    if cfg!(feature = "rustls") {
        Some(RedisTlsBackend::Rustls)
    } else if cfg!(feature = "native-tls") {
        Some(RedisTlsBackend::NativeTls)
    } else {
        None
    }
}

/// Where to connect: a complete Redis URL, or a base URL plus raw credentials.
#[derive(Clone, PartialEq, Eq)]
pub enum RedisEndpoint {
    /// A complete URL, credentials included and already percent-encoded.
    Url(String),
    /// A base URL without userinfo, plus the raw ACL username and password. `username = None`
    /// with a password is the password-only form of deployments without ACL users.
    Credentials {
        /// Absolute Redis URL without username or password.
        base_url: String,
        /// Raw ACL username.
        username: Option<String>,
        /// Raw password.
        password: Option<String>,
    },
}

impl std::fmt::Debug for RedisEndpoint {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // URLs carry credentials; never print them.
        match self {
            Self::Url(_) => formatter.write_str("RedisEndpoint::Url([REDACTED])"),
            Self::Credentials { .. } => {
                formatter.write_str("RedisEndpoint::Credentials([REDACTED])")
            }
        }
    }
}

/// Why a Redis client or connection could not be built. `Display` never shows the URL or the
/// credentials.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum RedisClientError {
    /// The base URL and credentials could not be combined (no host, userinfo already present,
    /// or a scheme that takes no credentials). The message names the rule, not the values.
    #[error("invalid Redis endpoint: {0}")]
    InvalidEndpoint(String),
    /// redis-rs rejected the URL.
    #[error("invalid Redis connection URL")]
    InvalidUrl(#[source] redis::RedisError),
    /// The endpoint requires TLS, and this build has no Redis TLS backend.
    #[error(
        "the Redis endpoint requires TLS ({scheme}://), but no Redis TLS backend is compiled in; \
         enable feature `rustls` or `native-tls` of aster_forge_redis"
    )]
    TlsBackendNotCompiled {
        /// The TLS URL scheme, such as `rediss`.
        scheme: &'static str,
    },
    /// The initial connection failed or timed out.
    #[error("the Redis connection could not be established")]
    Connect(#[source] redis::RedisError),
}

/// URL schemes that redis-rs serves over TLS.
const TLS_SCHEMES: [&str; 2] = ["rediss", "valkeys"];

/// Builds a client for `endpoint`. No connection is opened.
///
/// # Errors
///
/// [`RedisClientError::InvalidEndpoint`] when the base URL and credentials don't combine,
/// [`RedisClientError::TlsBackendNotCompiled`] for a TLS endpoint without a TLS backend, and
/// [`RedisClientError::InvalidUrl`] when redis-rs rejects the URL.
pub fn client(endpoint: &RedisEndpoint) -> Result<redis::Client, RedisClientError> {
    let url = match endpoint {
        RedisEndpoint::Url(url) => url.clone(),
        RedisEndpoint::Credentials {
            base_url,
            username,
            password,
        } => aster_forge_utils::url::url_with_credentials(
            base_url,
            username.as_deref(),
            password.as_deref(),
            "Redis base URL",
        )
        .map_err(|error| RedisClientError::InvalidEndpoint(error.to_string()))?
        .into(),
    };
    if tls_backend().is_none()
        && let Some(scheme) = tls_scheme(&url)
    {
        return Err(RedisClientError::TlsBackendNotCompiled { scheme });
    }
    redis::Client::open(url).map_err(RedisClientError::InvalidUrl)
}

/// The TLS scheme `url` starts with, if any. Like the URL parser, it ignores leading C0 controls
/// and spaces, and compares the scheme case-insensitively.
fn tls_scheme(url: &str) -> Option<&'static str> {
    let (scheme, _) = url
        .trim_start_matches(|c: char| c <= ' ')
        .split_once("://")?;
    TLS_SCHEMES
        .into_iter()
        .find(|tls| scheme.eq_ignore_ascii_case(tls))
}

/// Timeouts and reconnect limits for a [`ConnectionManager`]. There are no defaults: each
/// component states the latency it tolerates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RedisConnectionPolicy {
    /// Bound on each command's response.
    pub response_timeout: Duration,
    /// Bound on establishing a connection.
    pub connection_timeout: Duration,
    /// First reconnect delay.
    pub reconnect_min_delay: Duration,
    /// Largest reconnect delay.
    pub reconnect_max_delay: Duration,
    /// Reconnect attempts before a command fails.
    pub reconnect_retries: usize,
}

/// Connects a [`ConnectionManager`] for `client` under `policy`.
///
/// # Errors
///
/// [`RedisClientError::Connect`] when the first connection fails or times out.
pub async fn connection_manager(
    client: redis::Client,
    policy: RedisConnectionPolicy,
) -> Result<ConnectionManager, RedisClientError> {
    let config = redis::aio::ConnectionManagerConfig::new()
        .set_response_timeout(Some(policy.response_timeout))
        .set_connection_timeout(Some(policy.connection_timeout))
        .set_min_delay(policy.reconnect_min_delay)
        .set_max_delay(policy.reconnect_max_delay)
        .set_number_of_retries(policy.reconnect_retries);
    ConnectionManager::new_with_config(client, config)
        .await
        .map_err(RedisClientError::Connect)
}

#[cfg(test)]
mod tests;
