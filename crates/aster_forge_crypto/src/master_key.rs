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
    /// Constant-time in the key bytes (`subtle`); keys of different lengths
    /// compare unequal.
    fn eq(&self, other: &Self) -> bool {
        use subtle::ConstantTimeEq as _;
        bool::from(self.0.as_bytes().ct_eq(other.0.as_bytes()))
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

    #[test]
    fn subkeys_match_hkdf_sha256_without_salt() {
        // RFC 5869 HKDF-SHA256, no salt, IKM = the key bytes, info = the
        // label; computed independently. Pins the derivation so persisted
        // values keyed by a subkey stay valid across releases.
        let subkey = key(KEY).derive_subkey("aster-forge/test/v1");
        assert_eq!(
            crate::bytes_to_hex(subkey.as_slice()),
            "7b0a13fa44c859cb78447e0c410f1c58a2000048afd4043ce091d10d696ce0e8"
        );
    }

    #[test]
    fn distinct_character_boundary() {
        // 32 bytes either way: only the number of distinct characters differs.
        assert_eq!(
            problem(&"abcdefg".repeat(5)[..32]),
            Some(MasterKeyProblem::Weak)
        );
        assert_eq!(problem(&"abcdefgh".repeat(4)), None);
        assert_eq!(problem(&"abcdefghi".repeat(4)[..32]), None);
    }

    #[test]
    fn whitespace_of_every_kind_is_refused_at_either_end() {
        let valid = key_of_len(40);
        for padding in [" ", "\t", "\n", "\r", "\r\n", "\u{a0}", "\u{3000}"] {
            assert_eq!(
                problem(&format!("{padding}{valid}")),
                Some(MasterKeyProblem::SurroundingWhitespace),
                "{padding:?}"
            );
            assert_eq!(
                problem(&format!("{valid}{padding}")),
                Some(MasterKeyProblem::SurroundingWhitespace),
                "{padding:?}"
            );
        }
        assert_eq!(problem(" "), Some(MasterKeyProblem::SurroundingWhitespace));
        assert_eq!(
            problem(&" ".repeat(40)),
            Some(MasterKeyProblem::SurroundingWhitespace)
        );
    }

    #[test]
    fn keys_in_the_shapes_products_configure_are_accepted() {
        // `random_hex_secret` in both products: 32 random bytes as lowercase hex.
        assert_eq!(
            problem("3f8a1c9e5b7d2046e1a9c3b5d7f80214365879abcdef0123456789abcdef0a1b"),
            None
        );
        // The products' test key.
        assert_eq!(problem(KEY), None);
        // `openssl rand -base64 32`.
        assert_eq!(problem("q3J9vX2mL8pR4tY7wZ1aB5cD6eF0gH+iK/jN2oP3sQ="), None);
    }

    #[test]
    fn every_problem_is_actionable_and_never_echoes_the_key() {
        for (value, expected) in [
            ("short-secret-1234".to_string(), MasterKeyProblem::TooShort),
            (key_of_len(2000), MasterKeyProblem::TooLong),
            (
                format!("{} ", key_of_len(40)),
                MasterKeyProblem::SurroundingWhitespace,
            ),
            (
                format!("{}é", key_of_len(40)),
                MasterKeyProblem::InvalidCharacter,
            ),
            ("abcabcab".repeat(5), MasterKeyProblem::Weak),
        ] {
            let error = MasterKey::new(value.clone()).unwrap_err();
            assert_eq!(error, expected);
            let text = error.to_string();
            assert!(text.starts_with("invalid master key: "), "{text}");
            assert!(
                ["configure", "remove", "use"]
                    .iter()
                    .any(|remedy| text.contains(remedy)),
                "{text} names no remedy"
            );
            assert!(!text.contains(value.trim()), "{text}");
            assert!(!format!("{error:?}").contains(value.trim()));
        }
    }

    #[test]
    fn equality_compares_whole_keys() {
        let base = key_of_len(40);
        assert_eq!(key(&base), key(&base));
        // Same length, one byte differs (first, middle, last).
        for index in [0, 20, 39] {
            let mut bytes = base.clone().into_bytes();
            bytes[index] = if bytes[index] == b'z' { b'y' } else { b'z' };
            let other = String::from_utf8(bytes).unwrap();
            assert_ne!(key(&base), key(&other), "{index}");
        }
        // A prefix is not equal, in either order.
        assert_ne!(key(&key_of_len(32)), key(&key_of_len(33)));
        assert_ne!(key(&key_of_len(33)), key(&key_of_len(32)));
    }

    #[test]
    fn many_generated_keys_all_pass_validation() {
        for _ in 0..512 {
            let generated = MasterKey::generate();
            assert_eq!(problem(generated.expose_secret()), None);
        }
    }
}
