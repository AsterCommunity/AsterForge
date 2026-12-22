//! The secret envelope's text format, `v1:<nonce>:<ciphertext>` (feature
//! `secret-envelope-format`): the one parser of it, used by `decrypt_secret` and by
//! [`SecretEnvelope`], which checks the format of a stored envelope without a key.

use std::fmt;
use std::str::FromStr;

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};

use crate::{CryptoError, Result};

/// The envelope version this build writes and reads.
pub(crate) const ENVELOPE_VERSION: &str = "v1";
/// The AES-GCM nonce length in bytes.
pub(crate) const NONCE_LEN: usize = 12;
/// The AES-GCM tag length in bytes: every ciphertext `encrypt_secret` writes is at least this long
/// (the empty plaintext's is exactly this long).
pub(crate) const TAG_LEN: usize = 16;

/// The nonce and the ciphertext of `envelope`.
///
/// The input length is the caller's contract (A08-1): `split` does no size check and allocates
/// the decoded ciphertext proportionally; see `decrypt_secret`.
///
/// # Errors
///
/// [`CryptoError::InvalidSecretEnvelope`] for a malformed envelope (not three `:`-separated
/// parts, a nonce that is not 12 bytes of unpadded URL-safe base64, a ciphertext shorter than the
/// 16-byte tag) and
/// [`CryptoError::UnsupportedSecretEnvelopeVersion`] for another version.
pub(crate) fn split(envelope: &str) -> Result<([u8; NONCE_LEN], Vec<u8>)> {
    let mut parts = envelope.split(':');
    let version = parts.next().ok_or(CryptoError::InvalidSecretEnvelope)?;
    let nonce = parts.next().ok_or(CryptoError::InvalidSecretEnvelope)?;
    let ciphertext = parts.next().ok_or(CryptoError::InvalidSecretEnvelope)?;
    if parts.next().is_some() || nonce.is_empty() || ciphertext.is_empty() {
        return Err(CryptoError::InvalidSecretEnvelope);
    }
    if version != ENVELOPE_VERSION {
        return Err(CryptoError::UnsupportedSecretEnvelopeVersion);
    }

    #[expect(
        clippy::map_err_ignore,
        reason = "a malformed envelope reports no detail: no oracle for an attacker probing \
                  envelopes"
    )]
    let nonce = URL_SAFE_NO_PAD
        .decode(nonce)
        .map_err(|_| CryptoError::InvalidSecretEnvelope)?;
    #[expect(
        clippy::map_err_ignore,
        reason = "a malformed envelope reports no detail: no oracle for an attacker probing \
                  envelopes"
    )]
    let nonce: [u8; NONCE_LEN] = nonce
        .try_into()
        .map_err(|_| CryptoError::InvalidSecretEnvelope)?;
    #[expect(
        clippy::map_err_ignore,
        reason = "a malformed envelope reports no detail: no oracle for an attacker probing \
                  envelopes"
    )]
    let ciphertext = URL_SAFE_NO_PAD
        .decode(ciphertext)
        .map_err(|_| CryptoError::InvalidSecretEnvelope)?;
    if ciphertext.len() < TAG_LEN {
        return Err(CryptoError::InvalidSecretEnvelope);
    }
    Ok((nonce, ciphertext))
}

/// A well-formed secret envelope, as `encrypt_secret` and `SecretSealer::seal` (feature
/// `secret-envelope`) write it: the format is checked, the content is not (only opening it with
/// the key authenticates it). A setting stored sealed holds one, so a write that forgot to seal
/// is refused before it reaches the table.
///
/// ```
/// use aster_forge_crypto::{CryptoError, SecretEnvelope};
///
/// let envelope: SecretEnvelope = "v1:AAECAwQFBgcICQoL:c2VhbGVkLCAxNiBieXRlcw".parse()?;
/// assert_eq!(envelope.as_str(), "v1:AAECAwQFBgcICQoL:c2VhbGVkLCAxNiBieXRlcw");
/// assert!(matches!(
///     "a plaintext secret".parse::<SecretEnvelope>(),
///     Err(CryptoError::InvalidSecretEnvelope)
/// ));
/// # Ok::<(), CryptoError>(())
/// ```
///
/// `Debug` hides the envelope; errors never contain it.
///
/// `PartialEq` compares the envelope text with ordinary `==`: ciphertext is not a secret, so
/// comparing it need not be constant time (unlike `MasterKey`, which holds key material and
/// implements `PartialEq` in constant time). Do not copy this derive onto a type that holds a
/// secret (A08-2).
///
/// Like the parser it wraps, [`Self::parse`] has no input length cap: bound untrusted text before
/// parsing it (A08-1).
#[derive(Clone, PartialEq, Eq)]
pub struct SecretEnvelope(String);

impl SecretEnvelope {
    /// `text` when it is a well-formed envelope.
    ///
    /// The input length is the caller's contract (A08-1): parsing does no size check and
    /// allocates the decoded ciphertext proportionally.
    ///
    /// # Errors
    ///
    /// [`CryptoError::InvalidSecretEnvelope`] for a malformed envelope and
    /// [`CryptoError::UnsupportedSecretEnvelopeVersion`] for another version.
    pub fn parse(text: &str) -> Result<Self> {
        split(text)?;
        Ok(Self(text.to_owned()))
    }

    /// The envelope, as stored.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for SecretEnvelope {
    type Err = CryptoError;

    fn from_str(text: &str) -> Result<Self> {
        Self::parse(text)
    }
}

impl fmt::Display for SecretEnvelope {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl fmt::Debug for SecretEnvelope {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("SecretEnvelope(..)")
    }
}

#[cfg(test)]
mod tests;
