//! HTTP Basic authentication (RFC 7617): the credentials parser and the challenge, for every
//! Basic-authenticated route (the metrics scrape, a product's `WebDAV`).

#[cfg(feature = "actix")]
pub mod actix;
