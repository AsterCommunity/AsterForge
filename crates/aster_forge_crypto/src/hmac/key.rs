//! [`HmacSha256Key`]: a key for keyed stored hashes (feature `hmac`).

use std::sync::Arc;

use hmac::{Hmac, KeyInit, Mac as _};
use sha2::{Digest as _, Sha256};
use zeroize::Zeroizing;

use crate::{CryptoError, Result};

/// SHA-256's block: HMAC zero-pads a key of at most one block to it.
const BLOCK_BYTES: usize = 64;

/// An HMAC-SHA-256 key for keyed stored hashes: values a product stores only as a hash and that
/// are too short or guessable for an unkeyed one (a numeric code, an email address), so a copy of
/// the table cannot be reversed by hashing candidates without the key.
///
/// [`Self::derive`] takes it from the product's [`MasterKey`](crate::MasterKey) under a fixed,
/// versioned label (feature `master-key`): no extra secret to manage, and every instance of the
/// product derives the same key. [`Self::new`] takes a separate secret kept outside the database:
/// any non-empty length, as RFC 2104 allows (a key longer than one SHA-256 block is hashed first,
/// a shorter one is zero-padded). [`Self::mac_hex`] and [`Self::mac`] hash input given in parts and
/// cannot fail; [`Self::verify`] checks a tag against the same parts in constant time.
///
/// The key is held as the one block HMAC-SHA-256 uses, so the tag equals HMAC-SHA-256 under the
/// key as given. Clones share one allocation, it is zeroed when the last one is dropped, and
/// `Debug` never shows it.
///
/// ```
/// use aster_forge_crypto::HmacSha256Key;
///
/// let key = HmacSha256Key::new(&[0x42; 32]).expect("a non-empty key");
/// // A purpose prefix and newline separators keep the parts apart.
/// let stored = key.mac_hex(&[b"code\n", b"com.example.email-code", b"\n", b"123456"]);
/// assert_eq!(stored.len(), 64);
/// assert_eq!(
///     stored,
///     key.mac_hex(&[b"code\ncom.example.email-code\n123456"]),
///     "the parts are concatenated"
/// );
/// assert!(HmacSha256Key::new(b"secret").is_some());
/// assert!(HmacSha256Key::new(b"").is_none());
/// assert_eq!(format!("{key:?}"), "HmacSha256Key(..)");
/// ```
#[derive(Clone)]
pub struct HmacSha256Key(Arc<Zeroizing<[u8; BLOCK_BYTES]>>);

impl HmacSha256Key {
    /// Fewest key bytes [`Self::new`] accepts: a key cannot be empty. Shorter keys are
    /// zero-padded and longer ones hashed, as RFC 2104 §2 specifies, so there is no upper bound.
    pub const MIN_BYTES: usize = 1;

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
        Self::padded(master.derive_subkey(label).as_slice())
    }

    /// A key from `secret`, any non-empty length: a key longer than one SHA-256 block is hashed
    /// with SHA-256 first and a shorter one is zero-padded, as RFC 2104 §2 specifies, so the tag
    /// equals HMAC-SHA-256 under the key as given. `None` when `secret` is empty
    /// ([`Self::MIN_BYTES`]).
    #[must_use]
    pub fn new(secret: &[u8]) -> Option<Self> {
        (secret.len() >= Self::MIN_BYTES).then(|| Self::padded(secret))
    }

    /// The block HMAC-SHA-256 uses for `secret`: `secret` zero-padded to one block when it fits,
    /// or the 32-byte SHA-256 digest of `secret` zero-padded to the block when it is longer
    /// (RFC 2104 §2). `derive` passes a 32-byte HKDF subkey.
    fn padded(secret: &[u8]) -> Self {
        let mut block = Zeroizing::new([0_u8; BLOCK_BYTES]);
        if secret.len() > BLOCK_BYTES {
            use zeroize::Zeroize as _;

            let mut digest = Sha256::digest(secret);
            let mut normalized = Zeroizing::new([0_u8; 32]);
            for (slot, byte) in normalized.iter_mut().zip(digest.as_slice()) {
                *slot = *byte;
            }
            digest.as_mut_slice().zeroize();
            for (slot, byte) in block.iter_mut().zip(normalized.iter()) {
                *slot = *byte;
            }
        } else {
            for (slot, byte) in block.iter_mut().zip(secret) {
                *slot = *byte;
            }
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
        let mac = self.hmac(parts);
        let mut tag = Zeroizing::new([0_u8; 32]);
        tag.copy_from_slice(&mac.finalize().into_bytes());
        tag
    }

    /// Checks that `tag` is [`Self::mac`] of the concatenation of `parts`, in constant time: a
    /// wrong, truncated or extended tag is [`CryptoError::MacMismatch`], so `?` rejects it (no
    /// `Ok(false)`). The parts are not framed ([`Self::mac_hex`]).
    ///
    /// # Errors
    ///
    /// [`CryptoError::MacMismatch`] when `tag` is not the HMAC (including another length).
    pub fn verify(&self, parts: &[&[u8]], tag: &[u8]) -> Result<()> {
        #[expect(
            clippy::map_err_ignore,
            reason = "a mismatched tag reports no detail: `MacError` is opaque on purpose (no oracle)"
        )]
        self.hmac(parts)
            .verify_slice(tag)
            .map_err(|_| CryptoError::MacMismatch)?;
        Ok(())
    }

    /// HMAC-SHA-256 over `parts` under the block key. A block-sized key is HMAC's padded key as
    /// is, so initialization cannot fail.
    fn hmac(&self, parts: &[&[u8]]) -> Hmac<Sha256> {
        let mut mac = <Hmac<Sha256> as KeyInit>::new((&**self.0).into());
        for part in parts {
            mac.update(part);
        }
        mac
    }
}

impl std::fmt::Debug for HmacSha256Key {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("HmacSha256Key(..)")
    }
}

#[cfg(test)]
mod tests;
