//! JWT token contracts and their validation (feature `jwt`): the claims, keys and domains, the
//! verifier any stateless service uses, and the signer only the session store uses (feature
//! `accounts`), with its refresh ID source.

#[cfg(feature = "accounts")]
mod id_source;
mod jwt;

#[cfg(feature = "accounts")]
pub use id_source::{IdSource, RandomIdSource};
#[cfg(feature = "accounts")]
pub use jwt::JwtSigner;
#[cfg(feature = "accounts")]
pub(crate) use jwt::PairClaims;
pub use jwt::{
    AuthTokenPair, AuthTokenType, JwtAlgorithm, JwtDomain, JwtKey, JwtVerifier, Restriction,
    TokenClaims, TokenLifetimes, VerifiedToken,
};
