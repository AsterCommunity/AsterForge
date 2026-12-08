//! Shared cryptographic helpers for Aster services.
//!
//! The crate exposes password hashing, digest utilities, constant-time comparison
//! ([`constant_time_eq`], in every build), the stored hash of a presented secret (`TokenHash`,
//! feature `sha256`) and a versioned authenticated secret envelope shared by Aster products. It keeps the error surface narrow so services can map
//! cryptographic failures into their own API or domain errors without depending on
//! implementation-specific error types.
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

mod constant_time;
mod error;
pub mod hash;
#[cfg(feature = "hmac")]
mod hmac;
#[cfg(feature = "master-key")]
mod master_key;
#[cfg(feature = "secret-envelope")]
mod sealer;
#[cfg(feature = "secret-envelope")]
pub mod secret_envelope;
#[cfg(feature = "sha256")]
mod token_hash;

pub use constant_time::constant_time_eq;
pub use hash::bytes_to_hex;
#[cfg(feature = "password")]
pub use hash::{
    PasswordHashPolicy, PasswordHashVerification, PasswordHashVerificationLimits,
    PasswordHashWorkFactor, hash_password, hash_password_with_policy, validate_password_hash,
    verify_password, verify_password_with_policy,
};
#[cfg(feature = "sha256")]
pub use hash::{new_sha256, sha256_digest_to_hex, sha256_hex};
#[cfg(feature = "hmac")]
pub use hmac::{HmacAlgorithm, HmacTag, hmac_sha256_hex, hmac_sign, hmac_verify};
#[cfg(feature = "master-key")]
pub use master_key::{
    MAX_MASTER_KEY_BYTES, MIN_MASTER_KEY_BYTES, MIN_MASTER_KEY_DISTINCT_BYTES, MasterKey,
    MasterKeyProblem,
};
#[cfg(feature = "secret-envelope")]
pub use sealer::{OpenedSecret, SecretContext, SecretSealer};
#[cfg(feature = "secret-envelope")]
pub use secret_envelope::{decrypt_secret, encrypt_secret};
#[cfg(feature = "sha256")]
pub use token_hash::TokenHash;

pub use error::{CryptoError, LibraryError, PasswordHashPolicyProblem, UnsupportedPasswordHash};

/// Result type returned by `aster_forge_crypto` helpers.
pub type Result<T> = std::result::Result<T, CryptoError>;
