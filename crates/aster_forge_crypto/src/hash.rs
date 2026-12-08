//! Feature-selected password hashing and digest helpers.

#[cfg(feature = "password")]
#[path = "password.rs"]
mod password;
#[cfg(feature = "password")]
pub use password::{
    PasswordHashPolicy, PasswordHashVerification, PasswordHashVerificationLimits,
    PasswordHashWorkFactor, hash_password, hash_password_with_policy, validate_password_hash,
    verify_password, verify_password_with_policy,
};

use std::fmt::Write;

/// Computes the SHA-256 digest of `data` and returns lowercase hex. For input in several parts,
/// streamed or length-framed, use [`crate::Sha256Hasher`].
#[must_use]
#[cfg(feature = "sha256")]
pub fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = crate::Sha256Hasher::new();
    hasher.update(data);
    hasher.finalize_hex()
}

/// Encodes arbitrary bytes as lowercase hex.
#[must_use]
pub fn bytes_to_hex(bytes: &[u8]) -> String {
    let mut hex = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "sha256")]
    #[test]
    fn sha256_hex_matches_known_vectors_and_binary_input() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(&[0x00, 0xff, 0x10]),
            "2da45f2cd1f9c8e69a67abf7a6b26c282533d0a7686787a9533265418680d4d2"
        );
    }

    #[test]
    fn bytes_to_hex_encodes_lowercase_and_preserves_leading_zeroes() {
        assert_eq!(bytes_to_hex(&[]), "");
        assert_eq!(bytes_to_hex(&[0x00, 0x0f, 0x10, 0xab, 0xff]), "000f10abff");
    }
}
