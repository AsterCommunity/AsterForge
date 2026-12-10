//! Product-neutral `WebDAV` protocol engine contracts for Aster services.
//!
//! This crate owns `WebDAV` paths, request parsing, protocol preconditions, backend ports,
//! response models, and the values that describe a finished operation. Product repositories own
//! authentication, authorization, workspace scope, persistence, storage policy, quota, and audit
//! semantics.
//!
//! The modules are grouped by role:
//!
//! - [`wire`]: request heads, headers, XML bodies, Multi-Status, and the response model.
//! - [`methods`]: per-method planning and response composition.
//! - [`discovery`]: capability declarations, extension packages, and preferences.
//! - [`ports`]: the backends and credentials a product supplies.
//! - [`observe`]: the values a product builds to report a finished operation to its own sink.
//! - [`path`]: the canonical `WebDAV` path, which every group uses.
//! - `transport`: the optional Actix and Axum adapters (features `actix` and `axum`).
//! - `testing`: constructors for a product's tests of its own ports (feature `test-support`).
//!
//! Each public item has one path, in its module; the crate root re-exports nothing.
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::unreachable,
        clippy::expect_used,
        clippy::panic,
        clippy::unimplemented,
        clippy::todo,
        clippy::allow_attributes,
        clippy::allow_attributes_without_reason
    )
)]

pub mod discovery;
pub mod methods;
pub mod observe;
pub mod path;
pub mod ports;
#[cfg(feature = "test-support")]
pub mod testing;
#[cfg(any(feature = "actix", feature = "axum"))]
pub mod transport;
pub mod wire;
