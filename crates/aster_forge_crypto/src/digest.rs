//! Digests: lowercase hex encoding (every build), and with feature `sha256` the SHA-256 helpers
//! and `TokenHash`, the stored hash of a presented secret.

mod hex;
#[cfg(feature = "sha256")]
mod sha256;
#[cfg(feature = "sha384")]
mod sha384;
#[cfg(feature = "sha256")]
mod token_hash;

pub use hex::bytes_to_hex;
#[cfg(feature = "sha256")]
pub use sha256::{Sha256Hasher, sha256_hex};
#[cfg(feature = "sha384")]
pub use sha384::Sha384Hasher;
#[cfg(feature = "sha256")]
pub use token_hash::TokenHash;
