//! Shared cryptographic helpers for Aster services.
//!
//! The crate exposes password hashing, digest utilities (`sha256_hex` and the incremental,
//! length-framing `Sha256Hasher`, feature `sha256`), HMAC (`hmac_sign` and the keyed stored-hash
//! key `HmacSha256Key`, feature `hmac`), constant-time comparison ([`constant_time_eq`], in every
//! build), the stored hash of a presented secret (`TokenHash`, feature `sha256`) and a versioned
//! authenticated secret envelope shared by Aster products. It is the only Forge crate that
//! depends on hash, MAC or constant-time implementations (RFC 0001, amendment of 2026-12-08);
//! every other crate hashes through it. It keeps the error surface narrow so services can map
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
#[cfg(feature = "hmac")]
mod hmac_key;
#[cfg(feature = "master-key")]
mod master_key;
#[cfg(feature = "secret-envelope")]
mod sealer;
#[cfg(feature = "secret-envelope")]
pub mod secret_envelope;
#[cfg(feature = "sha256")]
mod sha256_hasher;
#[cfg(feature = "sha256")]
mod token_hash;

pub use constant_time::constant_time_eq;
pub use hash::bytes_to_hex;
#[cfg(feature = "sha256")]
pub use hash::sha256_hex;
#[cfg(feature = "password")]
pub use hash::{
    PasswordHashPolicy, PasswordHashVerification, PasswordHashVerificationLimits,
    PasswordHashWorkFactor, hash_password, hash_password_with_policy, validate_password_hash,
    verify_password, verify_password_with_policy,
};
#[cfg(feature = "hmac")]
pub use hmac::{HmacAlgorithm, HmacTag, hmac_sign, hmac_verify};
#[cfg(feature = "hmac")]
pub use hmac_key::HmacSha256Key;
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
pub use sha256_hasher::Sha256Hasher;
#[cfg(feature = "sha256")]
pub use token_hash::TokenHash;

pub use error::{CryptoError, LibraryError, PasswordHashPolicyProblem, UnsupportedPasswordHash};

/// Result type returned by `aster_forge_crypto` helpers.
pub type Result<T> = std::result::Result<T, CryptoError>;
