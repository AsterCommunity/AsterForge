//! SHA-256 (feature `sha256`): the one-shot [`sha256_hex`] and [`Sha256Hasher`], incremental
//! SHA-256 with length-framed fields.

use sha2::{Digest as _, Sha256};

/// Computes the SHA-256 digest of `data` and returns lowercase hex. For input in several parts,
/// streamed or length-framed, use [`crate::Sha256Hasher`].
#[must_use]
pub fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = crate::Sha256Hasher::new();
    hasher.update(data);
    hasher.finalize_hex()
}

/// An incremental SHA-256 hasher: the one way Forge and products hash input that comes in parts,
/// streamed or as a canonical encoding of several fields. A one-shot digest of one slice is
/// [`crate::sha256_hex`].
///
/// [`update`](Self::update) appends bytes as they are. [`update_framed`](Self::update_framed)
/// appends a field as its byte length (`u64`, big-endian) and then its bytes, so the fields of an
/// encoding cannot run into each other: `("ab", "c")` and `("a", "bc")` hash differently. A
/// persisted digest starts with a fixed, versioned tag (`update`) that separates its encoding from
/// every other SHA-256 input; changing the encoding means a new tag.
///
/// ```
/// use aster_forge_crypto::Sha256Hasher;
///
/// let mut hasher = Sha256Hasher::new();
/// hasher
///     .update(b"com.example.product/request/v1")
///     .update_framed(b"alice@example.com")
///     .update_framed(b"password_reset");
/// let digest: [u8; 32] = hasher.finalize();
///
/// // Moving a byte from one field to the next gives another digest.
/// let mut moved = Sha256Hasher::new();
/// moved
///     .update(b"com.example.product/request/v1")
///     .update_framed(b"alice@example.comp")
///     .update_framed(b"assword_reset");
/// assert_ne!(moved.finalize(), digest);
/// ```
///
/// `Debug` does not show the state, which is derived from the input.
#[derive(Clone, Default)]
pub struct Sha256Hasher(Sha256);

impl Sha256Hasher {
    /// A hasher over no input yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends `bytes` as they are.
    pub fn update(&mut self, bytes: &[u8]) -> &mut Self {
        self.0.update(bytes);
        self
    }

    /// Appends `bytes` as one field: its length in bytes as a big-endian `u64`, then the bytes.
    pub fn update_framed(&mut self, bytes: &[u8]) -> &mut Self {
        // A `usize` always fits a `u64` on the platforms Forge supports.
        self.0.update((bytes.len() as u64).to_be_bytes());
        self.0.update(bytes);
        self
    }

    /// The 32-byte digest of everything appended.
    #[must_use]
    pub fn finalize(self) -> [u8; 32] {
        self.0.finalize().into()
    }

    /// The digest of everything appended, as 64 lowercase hex characters.
    #[must_use]
    pub fn finalize_hex(self) -> String {
        crate::bytes_to_hex(&self.finalize())
    }
}

impl std::fmt::Debug for Sha256Hasher {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Sha256Hasher(..)")
    }
}

#[cfg(test)]
mod tests;
