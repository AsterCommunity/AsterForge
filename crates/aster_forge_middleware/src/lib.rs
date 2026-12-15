//! Shared HTTP middleware for Aster services.
//!
//! This crate contains product-neutral middleware mechanics and Actix/Axum adapters.
//! It keeps framework-specific code out of `aster_forge_api`,
//! which remains focused on framework-neutral response and pagination helpers.
//!
//! Each concern is one module: its framework-neutral core at the module root, and its adapters in
//! `actix` and `axum` submodules behind the features of the same names (for example
//! [`cors`] and `cors::actix`). Each public item has one path; the root re-exports nothing.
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

#[cfg(any(feature = "actix", feature = "axum"))]
pub mod basic_auth;
#[cfg(all(feature = "browser-session", any(feature = "actix", feature = "axum")))]
pub mod browser;
pub mod client_ip;
pub mod cors;
#[cfg(all(feature = "metrics", any(feature = "actix", feature = "axum")))]
pub mod metrics;
#[cfg(feature = "metrics-auth")]
pub mod metrics_auth;
pub mod rate_limit;
#[cfg(any(feature = "actix", feature = "axum"))]
pub mod request_id;
pub mod security_headers;

#[cfg(all(test, feature = "metrics", any(feature = "actix", feature = "axum")))]
mod test_support;

#[cfg(all(test, feature = "actix", feature = "axum"))]
mod contract_tests;
