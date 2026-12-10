//! JWT token contracts and their validation (feature `tokens`): the claims, keys and domains, and
//! the verifier any stateless service uses. Signing is the session store's alone (feature
//! `accounts`, `sessions::SessionTokens`): there is no public signer.

#[cfg(feature = "accounts")]
mod id_source;
mod jwt;

pub use crate::shared::setting::{
    JwtLeeway, JwtLeewayBounds, TokenBytes, TokenBytesBounds, TokenLifetime, TokenLifetimeBounds,
};
#[cfg(feature = "accounts")]
pub(crate) use id_source::{IdSource, RandomIdSource};
#[cfg(feature = "accounts")]
pub(crate) use jwt::JwtSigner;
#[cfg(feature = "accounts")]
pub(crate) use jwt::PairClaims;
pub use jwt::{
    AuthTokenPair, AuthTokenType, JwtAlgorithm, JwtDomain, JwtKey, JwtVerifier, Restriction,
    TokenClaims, TokenLifetimes, VerifiedToken,
};
