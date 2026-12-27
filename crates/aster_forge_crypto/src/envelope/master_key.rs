//! Validated master keys (feature `master-key`).
//!
//! [`MasterKey`] is the only way to hand a configured key to Forge:
//! construction rejects short, weak and malformed keys with one rule set, so
//! every product and every wrapper enforces the same minimum. Validate at
//! startup and refuse to start on a [`MasterKeyProblem`]: there is no
//! warn-and-continue mode. Purpose-bound subkeys come from
//! [`MasterKey::derive_subkey`]; sealing secrets with the key is
//! `SecretSealer` (feature `secret-envelope`).

use zeroize::Zeroizing;

/// Shortest master key accepted, in bytes.
pub const MIN_MASTER_KEY_BYTES: usize = 32;
/// Longest master key accepted, in bytes.
pub const MAX_MASTER_KEY_BYTES: usize = 1024;
/// Fewest distinct characters a master key must contain; rejects keys such as
/// a repeated character or a short repeated pattern.
///
/// This is a heuristic, not an entropy measure (A08-6): a 64-character hex key cycling through
/// 8 distinct digits passes it while carrying far less than 256 bits of entropy. Acceptance only
/// rejects the crudest mistakes; generate keys with [`MasterKey::generate`] (32 random bytes) or
/// supply equivalent randomness, and never read acceptance as a strength guarantee.
pub const MIN_MASTER_KEY_DISTINCT_BYTES: usize = 8;
/// Random bytes in a generated key (hex-encoded to twice as many characters).
const GENERATED_KEY_BYTES: usize = 32;

/// Why a master key was rejected: the error of [`MasterKey::new`]. Never
/// carries the key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum MasterKeyProblem {
    /// Shorter than [`MIN_MASTER_KEY_BYTES`].
    TooShort,
    /// Longer than [`MAX_MASTER_KEY_BYTES`].
    TooLong,
    /// Starts or ends with whitespace, which configuration editing tends to
    /// add or strip and which would silently change the key.
    SurroundingWhitespace,
    /// Contains a character outside printable ASCII.
    InvalidCharacter,
    /// Fewer than [`MIN_MASTER_KEY_DISTINCT_BYTES`] distinct characters.
    Weak,
}

impl std::fmt::Display for MasterKeyProblem {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::TooShort => {
                "invalid master key: shorter than 32 bytes; configure at least 32 printable \
                 ASCII characters, such as 64 hex characters from 32 random bytes"
            }
            Self::TooLong => {
                "invalid master key: longer than 1024 bytes; configure 32 to 1024 printable \
                 ASCII characters"
            }
            Self::SurroundingWhitespace => {
                "invalid master key: starts or ends with whitespace; remove the surrounding \
                 whitespace (keys are never trimmed)"
            }
            Self::InvalidCharacter => {
                "invalid master key: contains a character outside printable ASCII; use \
                 printable ASCII only, such as hex"
            }
            Self::Weak => {
                "invalid master key: fewer than 8 distinct characters; configure a random key, \
                 such as 64 hex characters from 32 random bytes"
            }
        })
    }
}

/// A validated master key: printable ASCII, [`MIN_MASTER_KEY_BYTES`] to
/// [`MAX_MASTER_KEY_BYTES`] long, no surrounding whitespace, at least
/// [`MIN_MASTER_KEY_DISTINCT_BYTES`] distinct characters. The key bytes are
/// used as given (never trimmed), so existing envelopes stay readable.
///
/// The rules are sanity checks (shape and a repetition heuristic), not an entropy guarantee:
/// [`MIN_MASTER_KEY_DISTINCT_BYTES`] is not a measure of entropy, so a low-entropy pattern that
/// still has 8 distinct characters is accepted; the product's key source must be random (A08-6).
///
/// `Debug` and `Display` never show the key, and its memory is zeroed on
/// drop.
#[derive(Clone)]
pub struct MasterKey(Zeroizing<String>);

impl MasterKey {
    /// Validates a configured key.
    ///
    /// # Errors
    ///
    /// Returns the [`MasterKeyProblem`]; it never contains the key.
    /// Surrounding whitespace is reported before length, so a padded key is
    /// named for what is wrong with it.
    pub fn new(key: impl Into<String>) -> std::result::Result<Self, MasterKeyProblem> {
        let key = Zeroizing::new(key.into());
        let bytes = key.as_bytes();
        let problem = if !key.is_empty() && key.trim() != key.as_str() {
            Some(MasterKeyProblem::SurroundingWhitespace)
        } else if bytes.len() < MIN_MASTER_KEY_BYTES {
            Some(MasterKeyProblem::TooShort)
        } else if bytes.len() > MAX_MASTER_KEY_BYTES {
            Some(MasterKeyProblem::TooLong)
        } else if !bytes.iter().all(|byte| (0x20..0x7f).contains(byte)) {
            Some(MasterKeyProblem::InvalidCharacter)
        } else if distinct_bytes(bytes) < MIN_MASTER_KEY_DISTINCT_BYTES {
            Some(MasterKeyProblem::Weak)
        } else {
            None
        };
        match problem {
            Some(problem) => Err(problem),
            None => Ok(Self(key)),
        }
    }

    /// A new random key: 32 bytes from a cryptographically secure generator
    /// seeded by the operating system, lowercase hex (64 characters), for
    /// writing back to configuration.
    #[must_use]
    pub fn generate() -> Self {
        use rand::RngExt as _;
        let key: Zeroizing<[u8; GENERATED_KEY_BYTES]> = Zeroizing::new(rand::rng().random());
        Self(Zeroizing::new(crate::bytes_to_hex(key.as_slice())))
    }

    /// The key, for writing it to configuration. Never log it.
    #[must_use]
    pub fn expose_secret(&self) -> &str {
        &self.0
    }

    /// A 32-byte subkey for one purpose: HKDF-SHA256 over the key with the
    /// fixed, versioned `label` as info (for example
    /// `aster-forge/verification-code-hash/v1`). Deterministic for one key and
    /// label; different labels give independent keys, so one master key can
    /// serve several purposes without reuse. Zeroed on drop.
    #[must_use]
    pub fn derive_subkey(&self, label: &'static str) -> Zeroizing<[u8; 32]> {
        let mut subkey = Zeroizing::new([0_u8; 32]);
        #[expect(
            clippy::let_underscore_must_use,
            reason = "expanding 32 bytes from SHA-256 never exceeds HKDF's output limit"
        )]
        let _ = hkdf::Hkdf::<sha2::Sha256>::new(None, self.0.as_bytes())
            .expand(label.as_bytes(), subkey.as_mut_slice());
        subkey
    }
}

impl PartialEq for MasterKey {
    /// Constant-time in the key bytes ([`crate::constant_time_eq`]); keys of
    /// different lengths compare unequal.
    fn eq(&self, other: &Self) -> bool {
        crate::constant_time_eq(self.0.as_bytes(), other.0.as_bytes())
    }
}

impl Eq for MasterKey {}

impl std::fmt::Debug for MasterKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("MasterKey(..)")
    }
}

impl std::fmt::Display for MasterKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("[redacted]")
    }
}

impl std::str::FromStr for MasterKey {
    type Err = MasterKeyProblem;

    /// Parses a configured key with [`MasterKey::new`]'s rules; the error is the
    /// [`MasterKeyProblem`], whose `Display` names the problem and never the key.
    fn from_str(key: &str) -> Result<Self, Self::Err> {
        Self::new(key)
    }
}

#[cfg(feature = "serde")]
impl serde::Serialize for MasterKey {
    /// Writes the key itself, for configuration storage only: the serialized form is the
    /// secret, so never log or return it.
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.expose_secret())
    }
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for MasterKey {
    /// Validates the key with [`MasterKey::new`]; a refused key reports its
    /// [`MasterKeyProblem`], never the value.
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct MasterKeyVisitor;

        impl serde::de::Visitor<'_> for MasterKeyVisitor {
            type Value = MasterKey;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a master key string")
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<MasterKey, E> {
                MasterKey::new(value).map_err(E::custom)
            }
        }

        deserializer.deserialize_str(MasterKeyVisitor)
    }
}

fn distinct_bytes(bytes: &[u8]) -> usize {
    let mut seen = [false; 256];
    for &byte in bytes {
        // Every `u8` indexes the 256 slots.
        if let Some(slot) = seen.get_mut(usize::from(byte)) {
            *slot = true;
        }
    }
    seen.iter().filter(|seen| **seen).count()
}

#[cfg(test)]
mod tests;
