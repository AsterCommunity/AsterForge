//! Validated master keys and purpose-bound sealing on top of the secret envelope.
//!
//! [`MasterKey`] is the only way to hand a configured key to
//! [`SecretSealer`]: construction rejects short, weak and malformed keys with
//! one rule set, so every product and every wrapper enforces the same minimum.
//! A [`SecretSealer`] binds a key to one [`SecretContext`] (the HKDF info of
//! the envelope), so a sealer for one purpose cannot open another purpose's
//! envelopes, and optionally keeps a previous key for decryption during a key
//! rotation.
//!
//! The envelope format is unchanged: a sealer with the same key bytes and
//! context reads every envelope [`crate::encrypt_secret`] wrote.

use zeroize::Zeroizing;

use crate::{CryptoError, Result, decrypt_secret, encrypt_secret};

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

    /// A new random key: 32 bytes from the operating system's generator,
    /// lowercase hex (64 characters), for writing back to configuration.
    #[must_use]
    pub fn generate() -> Self {
        use aes_gcm::aead::Generate as _;
        use zeroize::Zeroize as _;
        let mut key = aes_gcm::Key::<aes_gcm::Aes256Gcm>::generate();
        let encoded = Zeroizing::new(crate::bytes_to_hex(&key[..GENERATED_KEY_BYTES]));
        key.as_mut_slice().zeroize();
        Self(encoded)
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

/// The purpose an envelope is sealed for, used as its HKDF info, such as
/// `"asterdrive:mfa-secret:v1"`. A persistence contract: changing it makes
/// existing envelopes unreadable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SecretContext(&'static str);

impl SecretContext {
    /// A context from a literal. Declare contexts as constants; an empty
    /// context in a `const` fails compilation:
    ///
    /// ```compile_fail
    /// use aster_forge_crypto::SecretContext;
    /// const EMPTY: SecretContext = SecretContext::new("");
    /// ```
    ///
    /// # Panics
    ///
    /// Panics when `context` is empty (a compile error in a `const`).
    #[must_use]
    pub const fn new(context: &'static str) -> Self {
        assert!(!context.is_empty(), "secret context must not be empty");
        Self(context)
    }

    /// The context string.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        self.0
    }
}

/// Seals and opens envelopes for one [`SecretContext`] with a validated key,
/// optionally falling back to a previous key for opening.
#[derive(Clone)]
pub struct SecretSealer {
    context: SecretContext,
    current: MasterKey,
    previous: Option<MasterKey>,
}

impl std::fmt::Debug for SecretSealer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SecretSealer")
            .field("context", &self.context)
            .field("has_previous_key", &self.previous.is_some())
            .finish_non_exhaustive()
    }
}

/// A secret opened by [`SecretSealer::open`].
pub struct OpenedSecret {
    plaintext: Zeroizing<Vec<u8>>,
    needs_reseal: bool,
}

impl OpenedSecret {
    /// The plaintext. Zeroed when this value is dropped.
    #[must_use]
    pub fn plaintext(&self) -> &[u8] {
        &self.plaintext
    }

    /// The plaintext, owned and still zeroed on drop.
    #[must_use]
    pub fn into_plaintext(self) -> Zeroizing<Vec<u8>> {
        self.plaintext
    }

    /// Whether only the previous key opened it: seal it again with the
    /// current key to finish a rotation.
    #[must_use]
    pub const fn needs_reseal(&self) -> bool {
        self.needs_reseal
    }
}

impl std::fmt::Debug for OpenedSecret {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("OpenedSecret")
            .field("needs_reseal", &self.needs_reseal)
            .finish_non_exhaustive()
    }
}

impl SecretSealer {
    /// A sealer for `context` with `current` as its only key.
    #[must_use]
    pub const fn new(context: SecretContext, current: MasterKey) -> Self {
        Self {
            context,
            current,
            previous: None,
        }
    }

    /// Adds the key that was current before a rotation; [`open`](Self::open)
    /// falls back to it and reports [`OpenedSecret::needs_reseal`].
    #[must_use]
    pub fn with_previous(mut self, previous: MasterKey) -> Self {
        self.previous = Some(previous);
        self
    }

    /// The context this sealer is bound to.
    #[must_use]
    pub const fn context(&self) -> SecretContext {
        self.context
    }

    /// Seals `plaintext` with the current key; `aad` is authenticated, not
    /// stored.
    ///
    /// # Errors
    ///
    /// Returns a classified error when key derivation or encryption fails.
    pub fn seal(&self, aad: &[u8], plaintext: &[u8]) -> Result<String> {
        encrypt_secret(
            self.current.expose_secret().as_bytes(),
            self.context.as_str().as_bytes(),
            aad,
            plaintext,
        )
    }

    /// Opens an envelope with the current key, then with the previous key
    /// when the current one fails authentication.
    ///
    /// # Errors
    ///
    /// Returns [`CryptoError::SecretEnvelopeAuthentication`] when no key opens
    /// it (including an envelope of another context or AAD), or the
    /// classified error of a malformed envelope.
    pub fn open(&self, aad: &[u8], envelope: &str) -> Result<OpenedSecret> {
        let context = self.context.as_str().as_bytes();
        match decrypt_secret(
            self.current.expose_secret().as_bytes(),
            context,
            aad,
            envelope,
        ) {
            Ok(plaintext) => Ok(OpenedSecret {
                plaintext: Zeroizing::new(plaintext),
                needs_reseal: false,
            }),
            Err(CryptoError::SecretEnvelopeAuthentication) if self.previous.is_some() => {
                let previous = self
                    .previous
                    .as_ref()
                    .ok_or(CryptoError::SecretEnvelopeAuthentication)?;
                decrypt_secret(previous.expose_secret().as_bytes(), context, aad, envelope).map(
                    |plaintext| OpenedSecret {
                        plaintext: Zeroizing::new(plaintext),
                        needs_reseal: true,
                    },
                )
            }
            Err(error) => Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "forge-secret-envelope-test-master-key";
    const MFA: SecretContext = SecretContext::new("asterdrive:mfa-secret:v1");
    const STORAGE: SecretContext = SecretContext::new("asterdrive:storage-credential-token:v1");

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
    fn keys_and_errors_are_redacted() {
        let key = key(KEY);
        let sealer = SecretSealer::new(MFA, key.clone()).with_previous(key.clone());
        for text in [
            format!("{key:?}"),
            format!("{key}"),
            format!("{sealer:?}"),
            format!("{:?}", MasterKey::new(format!(" {KEY}")).unwrap_err()),
            MasterKey::new(format!(" {KEY}")).unwrap_err().to_string(),
        ] {
            assert!(!text.contains(KEY), "{text}");
        }
        let opened = sealer
            .open(b"aad", &sealer.seal(b"aad", b"plain-secret").unwrap())
            .unwrap();
        assert!(!format!("{opened:?}").contains("plain-secret"));
    }

    #[test]
    fn sealers_read_existing_envelopes_and_bind_their_context() {
        let mfa = SecretSealer::new(MFA, key(KEY));
        // The fixture written by `encrypt_secret` with the same key bytes.
        let opened = mfa
            .open(
                b"mfa_factor:7:totp",
                "v1:AAECAwQFBgcICQoL:pt1VIrNAcBeWaV0OT5oopWy1VJSEeAF3WeFu3yRJ_EE",
            )
            .unwrap();
        assert_eq!(opened.plaintext(), b"JBSWY3DPEHPK3PXP");
        assert!(!opened.needs_reseal());

        let sealed = mfa.seal(b"aad", b"secret").unwrap();
        let storage = SecretSealer::new(STORAGE, key(KEY));
        assert!(matches!(
            storage.open(b"aad", &sealed),
            Err(CryptoError::SecretEnvelopeAuthentication)
        ));
        assert!(matches!(
            mfa.open(b"other-aad", &sealed),
            Err(CryptoError::SecretEnvelopeAuthentication)
        ));
        assert_eq!(
            &*mfa.open(b"aad", &sealed).unwrap().into_plaintext(),
            b"secret"
        );
        assert_eq!(mfa.context(), MFA);
    }

    #[test]
    fn the_previous_key_opens_old_envelopes_and_asks_for_a_reseal() {
        let old = key(&key_of_len(40));
        let new = MasterKey::generate();
        let old_envelope = SecretSealer::new(MFA, old.clone())
            .seal(b"aad", b"secret")
            .unwrap();
        let rotating = SecretSealer::new(MFA, new.clone()).with_previous(old.clone());
        let opened = rotating.open(b"aad", &old_envelope).unwrap();
        assert_eq!(opened.plaintext(), b"secret");
        assert!(opened.needs_reseal());

        let resealed = rotating.seal(b"aad", opened.plaintext()).unwrap();
        let reopened = rotating.open(b"aad", &resealed).unwrap();
        assert!(!reopened.needs_reseal());
        // Without the previous key the old envelope is unreadable, and the
        // previous key never opens another context or AAD.
        assert!(
            SecretSealer::new(MFA, new.clone())
                .open(b"aad", &old_envelope)
                .is_err()
        );
        assert!(rotating.open(b"other", &old_envelope).is_err());
        assert!(
            SecretSealer::new(STORAGE, new)
                .with_previous(old)
                .open(b"aad", &old_envelope)
                .is_err()
        );
        // Malformed envelopes are not retried as authentication failures.
        assert!(matches!(
            rotating.open(b"aad", "v1:bad"),
            Err(CryptoError::InvalidSecretEnvelope)
        ));
    }
}
