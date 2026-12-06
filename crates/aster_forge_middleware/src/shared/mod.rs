//! Framework-neutral HTTP middleware mechanisms; product policy lives at transport boundaries.
/// Trusted-proxy client IP resolution behind both transports' `client_ip` adapters.
#[cfg(any(feature = "actix", feature = "axum"))]
pub(crate) mod client_ip;
/// Runtime CORS policies, preflight and response header mechanics.
pub mod cors;
/// CSRF tokens, source validation and typed errors.
pub mod csrf;
/// Rate-limit tiers (in process or deployment-wide), governor quotas and normalized keyed limiting.
pub mod rate_limit;
/// Browser security header defaults.
pub mod security_headers;
