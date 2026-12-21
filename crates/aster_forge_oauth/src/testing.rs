//! Bounded parser entry points for fuzz harnesses (`testing` feature).
//!
//! The functions return only whether the production strict parser accepted the bytes. They do
//! not expose signing, verification bypasses, unverified claims or network access.

use crate::oauth2::TokenResponse;
use crate::oidc::{UnverifiedIdToken, jose};

/// Parses a compact JWS structure without validating its signature or returning claims.
#[must_use]
pub fn accepts_compact_jws(input: &[u8]) -> bool {
    std::str::from_utf8(input)
        .ok()
        .is_some_and(|token| UnverifiedIdToken::parse(token).is_ok())
}

/// Parses a protected JOSE header with the production duplicate, depth and allow-list rules.
#[must_use]
pub fn accepts_jose_header(input: &[u8]) -> bool {
    jose::JoseHeader::parse(input).is_ok()
}

/// Parses a JWKS document with the production size, count and key rules.
#[must_use]
pub fn accepts_jwks(input: &[u8]) -> bool {
    crate::oidc::jwks::fuzz_parse_jwks(input)
}

/// Parses one JWK with the production key-family and parameter rules.
#[must_use]
pub fn accepts_jwk(input: &[u8]) -> bool {
    crate::oidc::jwks::fuzz_parse_jwk(input)
}

/// Parses an OIDC Discovery document as if its advertised issuer were configured.
#[must_use]
pub fn accepts_discovery(input: &[u8]) -> bool {
    crate::oidc::discovery::fuzz_parse(input)
}

/// Parses a successful OAuth token response with strict field and duplicate-member rules.
#[must_use]
pub fn accepts_token_response(input: &[u8]) -> bool {
    TokenResponse::parse(input).is_ok()
}
