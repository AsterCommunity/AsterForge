//! The `WebDAV` wire format: request heads, headers, XML bodies, and responses.
//!
//! These modules parse what a client sends and compose what the server answers. They hold no
//! method semantics; [`crate::methods`] decides what a request means.

pub mod headers;
pub mod multistatus;
pub mod request;
pub mod response;
pub mod xml;
