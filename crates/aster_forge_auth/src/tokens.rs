//! JWT token contracts and their validation (feature `accounts`): the claims, keys and domains, and
//! the verifier any stateless service uses. Signing is the session store's alone (feature
//! `accounts`, `sessions::SessionTokens`): there is no public signer.

mod id_source;
mod jwt;

pub use crate::shared::setting::{
    JwtLeeway, JwtLeewayBounds, TokenBytes, TokenBytesBounds, TokenLifetime, TokenLifetimeBounds,
};
pub(crate) use id_source::{IdSource, RandomIdSource};
pub(crate) use jwt::JwtSigner;
pub(crate) use jwt::PairClaims;
pub use jwt::{
    AuthTokenPair, AuthTokenType, JwtAlgorithm, JwtDomain, JwtKey, JwtVerifier, Restriction,
    TokenClaims, TokenEncodingError, TokenLifetimes, VerifiedToken,
};
