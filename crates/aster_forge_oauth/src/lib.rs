//! Product-neutral OAuth 2.0 and `OpenID` Connect client protocols.
//!
//! The only public domains are [`oauth2`] and [`oidc`]. JOSE parsing, JWKS selection and cache
//! coordination stay private so callers cannot turn an unverified token into an identity.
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

#[cfg(feature = "oauth2")]
mod json;
#[cfg(feature = "oauth2")]
pub mod oauth2;
#[cfg(feature = "oidc")]
pub mod oidc;
#[cfg(feature = "test-support")]
pub mod testing;
