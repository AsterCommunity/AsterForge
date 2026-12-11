//! HMAC (RFC 2104) with SHA-1, SHA-256, SHA-384 or SHA-512: one typed API for every algorithm,
//! and [`HmacSha256Key`], the key for keyed stored hashes.

mod key;

pub use key::HmacSha256Key;

use crate::{CryptoError, Result, bytes_to_hex};
use hmac::{Hmac, KeyInit, Mac};
use sha1::Sha1;
use sha2::{Sha256, Sha384, Sha512};

/// The hash an HMAC is computed with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HmacAlgorithm {
    /// HMAC-SHA-1: 20-byte tags. Only for protocols that fix it, such as TOTP and HOTP
    /// (RFC 6238, RFC 4226), which authenticator apps implement with SHA-1; HMAC-SHA-1 remains a
    /// sound MAC, but new designs use [`Self::Sha256`].
    Sha1,
    /// HMAC-SHA-256: 32-byte tags.
    Sha256,
    /// HMAC-SHA-384: 48-byte tags.
    Sha384,
    /// HMAC-SHA-512: 64-byte tags.
    Sha512,
}

/// A full-length HMAC tag of one [`HmacAlgorithm`].
#[derive(Clone, PartialEq, Eq)]
pub struct HmacTag(TagBytes);

#[derive(Clone, PartialEq, Eq)]
enum TagBytes {
    Sha1([u8; 20]),
    Sha256([u8; 32]),
    Sha384([u8; 48]),
    Sha512([u8; 64]),
}

impl HmacTag {
    /// The tag's bytes (20, 32, 48 or 64 of them).
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8] {
        match &self.0 {
            TagBytes::Sha1(bytes) => bytes,
            TagBytes::Sha256(bytes) => bytes,
            TagBytes::Sha384(bytes) => bytes,
            TagBytes::Sha512(bytes) => bytes,
        }
    }
}

impl std::fmt::Debug for HmacTag {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_tuple("HmacTag")
            .field(&bytes_to_hex(self.as_bytes()))
            .finish()
    }
}

/// Computes the HMAC of `data` under `key` with `algorithm`.
///
/// Products remain responsible for a high-entropy, purpose-specific key and its lifecycle.
///
/// # Errors
///
/// [`CryptoError::MessageAuthentication`] if the HMAC implementation rejects the key.
pub fn hmac_sign(algorithm: HmacAlgorithm, key: &[u8], data: &[u8]) -> Result<HmacTag> {
    Ok(HmacTag(match algorithm {
        HmacAlgorithm::Sha1 => TagBytes::Sha1(sign::<Hmac<Sha1>>(key, data)?.into()),
        HmacAlgorithm::Sha256 => TagBytes::Sha256(sign::<Hmac<Sha256>>(key, data)?.into()),
        HmacAlgorithm::Sha384 => TagBytes::Sha384(sign::<Hmac<Sha384>>(key, data)?.into()),
        HmacAlgorithm::Sha512 => TagBytes::Sha512(sign::<Hmac<Sha512>>(key, data)?.into()),
    }))
}

/// Checks that `tag` is the full-length HMAC of `data` under `key` with `algorithm`, in constant
/// time. A wrong or truncated tag is an error, so `?` rejects it.
///
/// # Errors
///
/// [`CryptoError::MacMismatch`] when `tag` is not the HMAC (including a tag of another length);
/// [`CryptoError::MessageAuthentication`] if the HMAC implementation rejects the key.
pub fn hmac_verify(algorithm: HmacAlgorithm, key: &[u8], data: &[u8], tag: &[u8]) -> Result<()> {
    match algorithm {
        HmacAlgorithm::Sha1 => verify::<Hmac<Sha1>>(key, data, tag),
        HmacAlgorithm::Sha256 => verify::<Hmac<Sha256>>(key, data, tag),
        HmacAlgorithm::Sha384 => verify::<Hmac<Sha384>>(key, data, tag),
        HmacAlgorithm::Sha512 => verify::<Hmac<Sha512>>(key, data, tag),
    }
}

fn keyed<M: Mac + KeyInit>(key: &[u8], data: &[u8]) -> Result<M> {
    let mut mac = <M as KeyInit>::new_from_slice(key)
        .map_err(|error| CryptoError::MessageAuthentication(error.into()))?;
    mac.update(data);
    Ok(mac)
}

fn sign<M: Mac + KeyInit>(key: &[u8], data: &[u8]) -> Result<hmac::digest::Output<M>> {
    Ok(keyed::<M>(key, data)?.finalize().into_bytes())
}

fn verify<M: Mac + KeyInit>(key: &[u8], data: &[u8], tag: &[u8]) -> Result<()> {
    let mac = keyed::<M>(key, data)?;
    #[expect(
        clippy::map_err_ignore,
        reason = "a mismatched tag reports no detail: `MacError` is opaque on purpose (no oracle)"
    )]
    mac.verify_slice(tag)
        .map_err(|_| CryptoError::MacMismatch)?;
    Ok(())
}

#[cfg(test)]
mod tests;
