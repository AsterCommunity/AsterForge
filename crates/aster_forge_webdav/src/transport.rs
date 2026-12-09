//! Optional HTTP framework adapters for the transport-neutral `WebDAV` model.
//!
//! Each adapter only converts request heads, bodies, and responses between its framework and
//! [`crate::wire`]; products keep routing, authentication, and storage.

#[cfg(feature = "actix")]
pub mod actix;
#[cfg(feature = "axum")]
pub mod axum;
