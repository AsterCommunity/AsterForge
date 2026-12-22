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
//!
//! Every public item is reached from the crate root; the modules (`password`, `digest`, `hmac`,
//! `envelope`) are private and only group the source by domain.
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
mod digest;
#[cfg(any(feature = "master-key", feature = "secret-envelope-format"))]
mod envelope;
mod error;
#[cfg(feature = "hmac")]
mod hmac;
#[cfg(feature = "password")]
mod password;
#[cfg(feature = "random")]
mod random;
#[cfg(feature = "signature")]
mod signature;

pub use constant_time::constant_time_eq;
#[cfg(feature = "sha384")]
pub use digest::Sha384Hasher;
pub use digest::bytes_to_hex;
#[cfg(feature = "sha256")]
pub use digest::{Sha256Hasher, TokenHash, sha256_hex};
#[cfg(feature = "secret-envelope-format")]
pub use envelope::SecretEnvelope;
#[cfg(feature = "master-key")]
pub use envelope::{
    MAX_MASTER_KEY_BYTES, MIN_MASTER_KEY_BYTES, MIN_MASTER_KEY_DISTINCT_BYTES, MasterKey,
    MasterKeyProblem,
};
#[cfg(feature = "secret-envelope")]
pub use envelope::{
    OpenedSecret, SealedWith, SecretContext, SecretSealer, decrypt_secret, encrypt_secret,
};
#[cfg(feature = "hmac")]
pub use hmac::{HmacAlgorithm, HmacSha256Key, HmacTag, hmac_sign, hmac_verify};
#[cfg(feature = "password")]
pub use password::{
    PasswordHashPolicy, PasswordHashVerification, PasswordHashVerificationLimits,
    PasswordHashWorkFactor, hash_password, validate_password_hash, verify_password,
};
#[cfg(feature = "random")]
pub use random::{RandomError, fill_random};
#[cfg(feature = "signature")]
pub use signature::{SignatureAlgorithm, SignatureError, SignaturePublicKey, SignatureVerifier};
#[cfg(feature = "test-support")]
pub use signature::{SignatureTestKey, TestKeyError};

pub use error::{CryptoError, LibraryError, PasswordHashPolicyProblem, UnsupportedPasswordHash};

/// Result type returned by `aster_forge_crypto` helpers.
pub type Result<T> = std::result::Result<T, CryptoError>;
