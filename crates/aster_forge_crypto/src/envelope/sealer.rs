//! Purpose-bound sealing on top of the secret envelope (feature
//! `secret-envelope`).
//!
//! A [`SecretSealer`] binds a [`MasterKey`] to one [`SecretContext`] (the
//! HKDF info of the envelope), so a sealer for one purpose cannot open
//! another purpose's envelopes, and optionally keeps a previous key for
//! decryption during a key rotation.
//!
//! The envelope format is unchanged: a sealer with the same key bytes and
//! context reads every envelope [`crate::encrypt_secret`] wrote.

use zeroize::Zeroizing;

use crate::{CryptoError, MasterKey, Result, decrypt_secret, encrypt_secret};

/// The purpose an envelope is sealed for, used as its HKDF info, such as
/// `"asterdrive:mfa-secret:v1"`. A persistence contract: changing it makes
/// existing envelopes unreadable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SecretContext(&'static str);

impl SecretContext {
    /// A context from a literal. Declare contexts as constants; an empty
    /// context in a `const` fails compilation:
    ///
    /// ```compile_fail,E0080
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
///
/// A legacy raw key that predates [`MasterKey`] validation is not a `SecretSealer`: open its
/// existing envelopes (and reseal them once) with [`decrypt_secret`] directly on the raw key
/// bytes, then seal through a sealer built from a validated [`MasterKey`] (#999).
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
    sealed_with: SealedWith,
}

/// Which of a [`SecretSealer`]'s keys opened a secret ([`OpenedSecret::sealed_with`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SealedWith {
    /// The current key: nothing to do.
    Current,
    /// Only the key that was current before a rotation: seal the secret again with the current
    /// key and store it, to finish the rotation.
    ///
    /// Until every such secret is resealed, the previous key stays configured (and in process
    /// memory), and every [`SecretSealer::open`] that fails authentication with the current key
    /// pays a second HKDF derivation and AES-GCM attempt against the previous key. The rotation
    /// window and how unmigrated secrets are found are the product's policy; Forge keeps no
    /// time bound or count (A08-3). Retiring the previous key before all its envelopes are
    /// resealed makes those envelopes unreadable.
    Previous,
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

    /// Which key opened it: after [`SealedWith::Previous`], seal it again with the current key
    /// to finish a rotation.
    #[must_use]
    pub const fn sealed_with(&self) -> SealedWith {
        self.sealed_with
    }
}

impl std::fmt::Debug for OpenedSecret {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("OpenedSecret")
            .field("sealed_with", &self.sealed_with)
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
    /// falls back to it and reports [`SealedWith::Previous`].
    ///
    /// Keep it only for the product's rotation window: while it is configured it stays in memory,
    /// and every open that misses with the current key tries it too. Reseal every
    /// [`SealedWith::Previous`] secret with `seal` and persist it before removing this key;
    /// removing it earlier makes unresealed envelopes unreadable (A08-3).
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
                sealed_with: SealedWith::Current,
            }),
            Err(CryptoError::SecretEnvelopeAuthentication) if self.previous.is_some() => {
                let previous = self
                    .previous
                    .as_ref()
                    .ok_or(CryptoError::SecretEnvelopeAuthentication)?;
                decrypt_secret(previous.expose_secret().as_bytes(), context, aad, envelope).map(
                    |plaintext| OpenedSecret {
                        plaintext: Zeroizing::new(plaintext),
                        sealed_with: SealedWith::Previous,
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
    fn sealers_and_opened_secrets_are_redacted() {
        let key = key(KEY);
        let sealer = SecretSealer::new(MFA, key.clone()).with_previous(key.clone());
        assert!(!format!("{sealer:?}").contains(KEY));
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
        assert_eq!(opened.sealed_with(), SealedWith::Current);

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
        let old = key("abcdefghijklmnopqrstuvwxyz0123456789abcd");
        let new = MasterKey::generate();
        let old_envelope = SecretSealer::new(MFA, old.clone())
            .seal(b"aad", b"secret")
            .unwrap();
        let rotating = SecretSealer::new(MFA, new.clone()).with_previous(old.clone());
        let opened = rotating.open(b"aad", &old_envelope).unwrap();
        assert_eq!(opened.plaintext(), b"secret");
        assert_eq!(opened.sealed_with(), SealedWith::Previous);

        let resealed = rotating.seal(b"aad", opened.plaintext()).unwrap();
        let reopened = rotating.open(b"aad", &resealed).unwrap();
        assert_eq!(reopened.sealed_with(), SealedWith::Current);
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
