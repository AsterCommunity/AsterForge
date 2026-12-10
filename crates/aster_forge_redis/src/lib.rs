//! Redis client construction for Aster services, and the one place that chooses the Redis TLS
//! backend.
//!
//! Cargo unifies every crate's features onto the single `redis` crate, so a TLS backend chosen
//! in `aster_forge_cache`, another in `aster_forge_events` and a third in `aster_forge_config`
//! would silently merge, and redis-rs would pick one of them. This crate owns that choice, the
//! way `aster_forge_db` owns the database one (RFC 0003, #166):
//!
//! - one of `rustls-aws-lc-rs` (default) or `native-tls` chooses the backend at compile time.
//!   Both are a compile error: redis-rs cannot choose per connection and would silently use
//!   rustls. `rustls-aws-lc-rs` also enables the product-wide rustls crypto provider in
//!   `aster_forge_tls`.
//! - None is allowed. An endpoint that requires TLS (`rediss://`, `valkeys://`) then fails at
//!   construction with [`RedisClientError::Tls`], whose source names the features.
//! - `aster_forge_cache`, `aster_forge_events` and `aster_forge_config` depend on this crate with
//!   `default-features = false` and choose no TLS themselves; the product chooses it here.
//! - Nothing installs a rustls provider. redis-rs builds its TLS configuration with
//!   `rustls::ClientConfig::builder()`, which uses rustls's process default, and rustls derives
//!   that default from its features because `aster_forge_tls` guarantees exactly one provider.
//!
//! The crate also owns what those crates used to repeat: turning a [`RedisEndpoint`] (a complete
//! URL, or a base URL plus raw credentials) into a [`redis::Client`], and building a
//! [`ConnectionManager`] with explicit timeouts and reconnect limits ([`RedisConnectionPolicy`]).
//! Errors never contain the URL or the credentials: a redis-rs error is kept as a
//! [`RedisDriverError`], which prints only its kind and code and owns the one Redis
//! unavailability check ([`RedisDriverError::is_unavailable`]) cache, events and config share.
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

// One TLS backend per crate (#166): redis-rs silently prefers rustls when both integrations are
// compiled in, so a second one would leave the choice to a dependency edge.
#[cfg(all(feature = "rustls-aws-lc-rs", feature = "native-tls"))]
compile_error!(
    "aster_forge_redis: features `rustls-aws-lc-rs` and `native-tls` choose the Redis TLS backend \
     and are mutually exclusive; enable exactly one (or none), and find the edge that enabled the \
     other with `cargo tree -e features -i aster_forge_redis`"
);

use std::time::Duration;

mod driver_error;

use aster_forge_tls::TlsNotCompiled;
pub use driver_error::RedisDriverError;
pub use redis;
pub use redis::aio::ConnectionManager;

/// Whether this build has a Redis TLS backend.
const TLS_COMPILED: bool = cfg!(any(feature = "rustls-aws-lc-rs", feature = "native-tls"));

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

/// Why a Redis client or connection could not be built. Neither `Display` nor `Debug` shows the
/// URL or the credentials, and every source is safe to log.
#[derive(Debug, thiserror::Error)]
pub enum RedisClientError {
    /// The base URL and credentials could not be combined (no host, userinfo already present,
    /// or a scheme that takes no credentials). The source names the rule, not the values.
    #[error("invalid Redis endpoint")]
    InvalidEndpoint(#[source] aster_forge_utils::UtilsError),
    /// redis-rs rejected the URL.
    #[error("invalid Redis connection URL")]
    InvalidUrl(#[source] RedisDriverError),
    /// The endpoint requires TLS (`rediss://`, `valkeys://`), but this crate was built without a
    /// TLS backend; the source names the feature to enable. Nothing connected.
    #[error("the Redis endpoint requires TLS, which this build lacks")]
    Tls(#[source] TlsNotCompiled),
    /// The first connection failed or timed out (a caller's first command reports it, see
    /// [`connection_manager`]), or redis-rs refused the manager's configuration.
    #[error("the Redis connection could not be established")]
    Connect(#[source] RedisDriverError),
}

/// URL schemes that redis-rs serves over TLS, with what [`TlsNotCompiled`] says required TLS.
const TLS_SCHEMES: [(&str, &str); 2] = [
    ("rediss", "a `rediss://` Redis endpoint"),
    ("valkeys", "a `valkeys://` Redis endpoint"),
];

/// Builds a client for `endpoint`. No connection is opened.
///
/// # Errors
///
/// [`RedisClientError::InvalidEndpoint`] when the base URL and credentials don't combine,
/// [`RedisClientError::Tls`] for a TLS endpoint without a TLS backend, and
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
        .map_err(RedisClientError::InvalidEndpoint)?
        .into(),
    };
    if !TLS_COMPILED && let Some(what) = tls_scheme(&url) {
        return Err(RedisClientError::Tls(TlsNotCompiled {
            krate: "aster_forge_redis",
            what,
        }));
    }
    redis::Client::open(url).map_err(|error| RedisClientError::InvalidUrl(error.into()))
}

/// What requires TLS when `url` starts with a TLS scheme, if it does. Like the URL parser, it
/// ignores leading C0 controls and spaces, and compares the scheme case-insensitively.
fn tls_scheme(url: &str) -> Option<&'static str> {
    let (scheme, _) = url
        .trim_start_matches(|c: char| c <= ' ')
        .split_once("://")?;
    TLS_SCHEMES
        .into_iter()
        .find(|(tls, _)| scheme.eq_ignore_ascii_case(tls))
        .map(|(_, what)| what)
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

/// Builds a [`ConnectionManager`] for `client` under `policy`, without connecting: the manager
/// connects on its first command and, after a connection failure, reconnects on the next one by
/// itself. A Redis that is down when the process starts is therefore picked up when it comes
/// back, with no new manager. A caller that must know at startup whether Redis answers sends a
/// command (`aster_forge_cache` sends `PING`); that command's error is the first connection's,
/// a [`RedisDriverError`] that [`RedisDriverError::is_unavailable`] classifies.
///
/// Call it inside a Tokio runtime: the manager spawns its reconnect task there.
///
/// # Errors
///
/// [`RedisClientError::Connect`] when redis-rs refuses the manager's configuration. The
/// configuration this function builds is always accepted, so in practice it does not fail.
pub fn connection_manager(
    client: redis::Client,
    policy: RedisConnectionPolicy,
) -> Result<ConnectionManager, RedisClientError> {
    let config = redis::aio::ConnectionManagerConfig::new()
        .set_response_timeout(Some(policy.response_timeout))
        .set_connection_timeout(Some(policy.connection_timeout))
        .set_min_delay(policy.reconnect_min_delay)
        .set_max_delay(policy.reconnect_max_delay)
        .set_number_of_retries(policy.reconnect_retries);
    ConnectionManager::new_lazy_with_config(client, config)
        .map_err(|error| RedisClientError::Connect(error.into()))
}

#[cfg(test)]
mod tests;
