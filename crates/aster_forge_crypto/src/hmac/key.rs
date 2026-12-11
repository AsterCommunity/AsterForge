//! [`HmacSha256Key`]: a key for keyed stored hashes (feature `hmac`).

use std::sync::Arc;

use hmac::{Hmac, KeyInit, Mac as _};
use sha2::Sha256;
use zeroize::Zeroizing;

/// SHA-256's block: HMAC zero-pads a key of at most one block to it.
const BLOCK_BYTES: usize = 64;

/// An HMAC-SHA-256 key for keyed stored hashes: values a product stores only as a hash and that
/// are too short or guessable for an unkeyed one (a numeric code, an email address), so a copy of
/// the table cannot be reversed by hashing candidates without the key.
///
/// [`Self::derive`] takes it from the product's [`MasterKey`](crate::MasterKey) under a fixed,
/// versioned label (feature `master-key`): no extra secret to manage, and every instance of the
/// product derives the same key. [`Self::new`] takes a separate secret kept outside the database.
/// [`Self::mac_hex`] hashes input given in parts and cannot fail.
///
/// The key is held zero-padded to SHA-256's block, which is how HMAC uses a key of at most one
/// block, so the tag equals HMAC-SHA-256 under the key as given. Clones share one allocation, it
/// is zeroed when the last one is dropped, and `Debug` never shows it.
///
/// ```
/// use aster_forge_crypto::HmacSha256Key;
///
/// let key = HmacSha256Key::new(&[0x42; 32]).expect("32 to 64 bytes");
/// // A purpose prefix and newline separators keep the parts apart.
/// let stored = key.mac_hex(&[b"code\n", b"com.example.email-code", b"\n", b"123456"]);
/// assert_eq!(stored.len(), 64);
/// assert_eq!(
///     stored,
///     key.mac_hex(&[b"code\ncom.example.email-code\n123456"]),
///     "the parts are concatenated"
/// );
/// assert!(HmacSha256Key::new(&[0x42; 31]).is_none());
/// assert_eq!(format!("{key:?}"), "HmacSha256Key(..)");
/// ```
#[derive(Clone)]
pub struct HmacSha256Key(Arc<Zeroizing<[u8; BLOCK_BYTES]>>);

impl HmacSha256Key {
    /// Fewest key bytes [`Self::new`] accepts: SHA-256's output length, the shortest key
    /// RFC 2104 recommends.
    pub const MIN_BYTES: usize = 32;
    /// Most key bytes [`Self::new`] accepts: one SHA-256 block. A longer key would be hashed
    /// first and adds no strength.
    pub const MAX_BYTES: usize = BLOCK_BYTES;

    /// The key derived from `master` for one purpose: the 32-byte HKDF-SHA256 subkey with the
    /// fixed, versioned `label` ([`MasterKey::derive_subkey`](crate::MasterKey::derive_subkey)).
    /// Deterministic for one master key and label; different labels give independent keys.
    /// Rotating the master key changes every derived key, so stored hashes made with the old one
    /// no longer match.
    ///
    /// ```
    /// use aster_forge_crypto::{HmacSha256Key, MasterKey};
    ///
    /// let master = MasterKey::generate();
    /// let key = HmacSha256Key::derive(&master, "com.example.product/code-hash/v1");
    /// let again = HmacSha256Key::derive(&master, "com.example.product/code-hash/v1");
    /// let other = HmacSha256Key::derive(&master, "com.example.product/cooldown/v1");
    /// assert_eq!(key.mac_hex(&[b"123456"]), again.mac_hex(&[b"123456"]));
    /// assert_ne!(key.mac_hex(&[b"123456"]), other.mac_hex(&[b"123456"]));
    /// ```
    #[cfg(feature = "master-key")]
    #[must_use]
    pub fn derive(master: &crate::MasterKey, label: &'static str) -> Self {
        Self::from_array(&master.derive_subkey(label))
    }

    /// A key from `secret`, [`Self::MIN_BYTES`] to [`Self::MAX_BYTES`] bytes; `None` for another
    /// length.
    #[must_use]
    pub fn new(secret: &[u8]) -> Option<Self> {
        if !(Self::MIN_BYTES..=Self::MAX_BYTES).contains(&secret.len()) {
            return None;
        }
        let mut block = Zeroizing::new([0_u8; BLOCK_BYTES]);
        block.get_mut(..secret.len())?.copy_from_slice(secret);
        Some(Self(Arc::new(block)))
    }

    /// `secret`, which its type bounds to one block, zero-padded to the block.
    #[cfg(feature = "master-key")]
    fn from_array<const N: usize>(secret: &[u8; N]) -> Self {
        const { assert!(N <= BLOCK_BYTES, "an HMAC-SHA-256 key is at most one block") };
        let mut block = Zeroizing::new([0_u8; BLOCK_BYTES]);
        for (slot, byte) in block.iter_mut().zip(secret) {
            *slot = *byte;
        }
        Self(Arc::new(block))
    }

    /// HMAC-SHA-256 over the concatenation of `parts`, as 64 lowercase hex characters: the form
    /// products store and compare with [`crate::constant_time_eq`]. The parts are not framed, so
    /// a caller whose parts could shift into each other separates them (fixed separators that
    /// cannot occur in the parts, or [`crate::Sha256Hasher::update_framed`]-style lengths).
    #[must_use]
    pub fn mac_hex(&self, parts: &[&[u8]]) -> String {
        crate::bytes_to_hex(&self.mac(parts)[..])
    }

    /// HMAC-SHA-256 over the concatenation of `parts`, as the 32 tag bytes, zeroed on drop: for a
    /// tag that is itself a secret (a link secret derived from its inputs), never stored. The
    /// parts are not framed ([`Self::mac_hex`]).
    #[must_use]
    pub fn mac(&self, parts: &[&[u8]]) -> Zeroizing<[u8; 32]> {
        // A block-sized key is HMAC's padded key as is, so this cannot fail.
        let mut mac = <Hmac<Sha256> as KeyInit>::new((&**self.0).into());
        for part in parts {
            mac.update(part);
        }
        let mut tag = Zeroizing::new([0_u8; 32]);
        tag.copy_from_slice(&mac.finalize().into_bytes());
        tag
    }
}

impl std::fmt::Debug for HmacSha256Key {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("HmacSha256Key(..)")
    }
}

#[cfg(test)]
mod tests;
