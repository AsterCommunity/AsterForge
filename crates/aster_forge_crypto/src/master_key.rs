//! Validated master keys (feature `master-key`).
//!
//! [`MasterKey`] is the only way to hand a configured key to Forge:
//! construction rejects short, weak and malformed keys with one rule set, so
//! every product and every wrapper enforces the same minimum. Purpose-bound
//! subkeys come from [`MasterKey::derive_subkey`]; sealing secrets with the
//! key is `SecretSealer` (feature `secret-envelope`).

use zeroize::Zeroizing;

/// Shortest master key accepted, in bytes.
pub const MIN_MASTER_KEY_BYTES: usize = 32;
/// Longest master key accepted, in bytes.
pub const MAX_MASTER_KEY_BYTES: usize = 1024;
/// Fewest distinct characters a master key must contain; rejects keys such as
/// a repeated character or a short repeated pattern.
pub const MIN_MASTER_KEY_DISTINCT_BYTES: usize = 8;
/// Random bytes in a generated key (hex-encoded to twice as many characters).
const GENERATED_KEY_BYTES: usize = 32;

/// Why a master key was rejected: the error of [`MasterKey::new`]. Never
/// carries the key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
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
            Self::TooShort => "invalid master key: shorter than 32 bytes",
            Self::TooLong => "invalid master key: longer than 1024 bytes",
            Self::SurroundingWhitespace => "invalid master key: surrounded by whitespace",
            Self::InvalidCharacter => "invalid master key: not printable ASCII",
            Self::Weak => "invalid master key: too few distinct characters",
        })
    }
}

/// A validated master key: printable ASCII, [`MIN_MASTER_KEY_BYTES`] to
/// [`MAX_MASTER_KEY_BYTES`] long, no surrounding whitespace, at least
/// [`MIN_MASTER_KEY_DISTINCT_BYTES`] distinct characters. The key bytes are
/// used as given (never trimmed), so existing envelopes stay readable.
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
        // Expanding 32 bytes from SHA-256 never exceeds HKDF's output limit.
        let _ = hkdf::Hkdf::<sha2::Sha256>::new(None, self.0.as_bytes())
            .expand(label.as_bytes(), subkey.as_mut_slice());
        subkey
    }
}

impl PartialEq for MasterKey {
    fn eq(&self, other: &Self) -> bool {
        constant_time_eq(self.0.as_bytes(), other.0.as_bytes())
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

fn distinct_bytes(bytes: &[u8]) -> usize {
    let mut seen = [false; 256];
    let mut count = 0;
    for &byte in bytes {
        let slot = &mut seen[usize::from(byte)];
        if !*slot {
            *slot = true;
            count += 1;
        }
    }
    count
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .fold(0_u8, |difference, (a, b)| difference | (a ^ b))
            == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "forge-secret-envelope-test-master-key";

    fn key(value: &str) -> MasterKey {
        MasterKey::new(value).unwrap()
    }

    #[test]
    fn subkeys_are_deterministic_per_label() {
        let master = MasterKey::generate();
        let first = master.derive_subkey("aster-forge/test/v1");
        assert_eq!(*first, *master.derive_subkey("aster-forge/test/v1"));
        assert_ne!(*first, *master.derive_subkey("aster-forge/test/v2"));
        assert_ne!(
            *first,
            *MasterKey::generate().derive_subkey("aster-forge/test/v1")
        );
    }

    fn problem(value: &str) -> Option<MasterKeyProblem> {
        MasterKey::new(value).err()
    }

    /// 32 distinct-enough printable characters, varied by length.
    fn key_of_len(len: usize) -> String {
        "abcdefghijklmnopqrstuvwxyz0123456789"
            .chars()
            .cycle()
            .take(len)
            .collect()
    }

    #[test]
    fn keys_and_errors_are_redacted() {
        let key = key(KEY);
        for text in [
            format!("{key:?}"),
            format!("{key}"),
            format!("{:?}", MasterKey::new(format!(" {KEY}")).unwrap_err()),
            MasterKey::new(format!(" {KEY}")).unwrap_err().to_string(),
        ] {
            assert!(!text.contains(KEY), "{text}");
        }
    }

    #[test]
    fn length_boundaries() {
        assert_eq!(problem(&key_of_len(31)), Some(MasterKeyProblem::TooShort));
        assert_eq!(problem(&key_of_len(32)), None);
        assert_eq!(problem(&key_of_len(33)), None);
        assert_eq!(problem(&key_of_len(1024)), None);
        assert_eq!(problem(&key_of_len(1025)), Some(MasterKeyProblem::TooLong));
        assert_eq!(problem(""), Some(MasterKeyProblem::TooShort));
        // Whitespace is named before length: a padded short key is reported
        // for the padding, not only its length.
        assert_eq!(
            problem(" short "),
            Some(MasterKeyProblem::SurroundingWhitespace)
        );
        assert_eq!(
            problem(&format!("{} ", key_of_len(1100))),
            Some(MasterKeyProblem::SurroundingWhitespace)
        );
    }

    #[test]
    fn encodings_whitespace_and_weak_keys_are_rejected() {
        let valid = key_of_len(40);
        for (value, expected) in [
            (format!(" {valid}"), MasterKeyProblem::SurroundingWhitespace),
            (
                format!("{valid}\n"),
                MasterKeyProblem::SurroundingWhitespace,
            ),
            (
                format!("{valid}\t"),
                MasterKeyProblem::SurroundingWhitespace,
            ),
            (format!("{valid}é"), MasterKeyProblem::InvalidCharacter),
            (
                format!("{valid}\u{7f}x"),
                MasterKeyProblem::InvalidCharacter,
            ),
            (format!("ab\tcd{valid}"), MasterKeyProblem::InvalidCharacter),
            ("a".repeat(64), MasterKeyProblem::Weak),
            ("abcdefg".repeat(10), MasterKeyProblem::Weak),
        ] {
            assert_eq!(problem(&value), Some(expected), "{value:?}");
        }
        // Inner spaces and exactly the distinct minimum are fine.
        assert_eq!(
            problem(&format!("{} {}", key_of_len(20), key_of_len(20))),
            None
        );
        assert_eq!(problem(&"abcdefgh".repeat(4)), None);
    }

    #[test]
    fn generated_keys_are_valid_random_hex() {
        let first = MasterKey::generate();
        let second = MasterKey::generate();
        assert_eq!(first.expose_secret().len(), 64);
        assert!(
            first
                .expose_secret()
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        );
        assert_ne!(first, second);
        assert_eq!(MasterKey::new(first.expose_secret()).unwrap(), first);
    }
}
