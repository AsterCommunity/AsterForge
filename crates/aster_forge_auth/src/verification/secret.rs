//! Secrets and their hashes: link secrets ([`LinkSecret`]), codes and the key they are hashed
//! with ([`CodeHashKey`]), and the per-issue fence ([`IssueId`]).

use std::sync::Arc;

use aster_forge_crypto::{MasterKey, bytes_to_hex};
use data_encoding::BASE64URL_NOPAD;
use hmac::{Hmac, KeyInit, Mac as _};
use rand::RngExt as _;
use sha2::{Digest as _, Sha256};
use zeroize::Zeroizing;

use super::error::{Result, VerificationField, VerificationFieldProblem, invalid};
use super::policy::{CodePolicy, MAX_CODE_DIGITS, MIN_CODE_DIGITS};
use super::subject::{VerificationPurpose, VerificationSubject};

/// Bytes of randomness in a link secret.
const LINK_SECRET_BYTES: usize = 32;
/// Characters of a link secret: 32 bytes as unpadded base64url.
pub const LINK_SECRET_CHARS: usize = 43;

/// The HKDF label [`CodeHashKey::derive`] uses; versioned, so another derivation is a new label.
pub const CODE_HASH_KEY_LABEL: &str = "aster-forge/verification-code-hash/v1";
/// Fewest bytes of a key given to [`CodeHashKey::new`].
pub const MIN_CODE_HASH_KEY_BYTES: usize = 32;
/// Most bytes of a key given to [`CodeHashKey::new`]: one SHA-256 block.
pub const MAX_CODE_HASH_KEY_BYTES: usize = 64;

/// The secret of a link token: 256 random bits as 43 unpadded base64url characters, for the
/// link the product mails. Only its SHA-256 is stored. `Debug` hides it, and it is zeroed on
/// drop.
#[derive(Clone)]
pub struct LinkSecret {
    bytes: Zeroizing<[u8; LINK_SECRET_BYTES]>,
    encoded: Zeroizing<String>,
}

impl LinkSecret {
    pub(super) fn generate() -> Self {
        let mut bytes = Zeroizing::new([0_u8; LINK_SECRET_BYTES]);
        rand::rng().fill(&mut bytes[..]);
        let encoded = Zeroizing::new(BASE64URL_NOPAD.encode(&bytes[..]));
        Self { bytes, encoded }
    }

    /// The secret from a link: exactly [`LINK_SECRET_CHARS`] base64url characters in canonical
    /// form, else `None` (malformed: no token can match it).
    #[must_use]
    pub fn parse(input: &str) -> Option<Self> {
        if input.len() != LINK_SECRET_CHARS {
            return None;
        }
        let mut bytes = Zeroizing::new([0_u8; LINK_SECRET_BYTES]);
        // Canonical only (the decoder checks that the last character's unused bits are zero),
        // so one secret has one spelling.
        let written = BASE64URL_NOPAD
            .decode_mut(input.as_bytes(), &mut bytes[..])
            .ok()?;
        (written == LINK_SECRET_BYTES).then(|| Self {
            bytes,
            encoded: Zeroizing::new(input.to_owned()),
        })
    }

    /// The secret, to put into the link.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.encoded
    }

    /// The stored form: lowercase hex SHA-256 of the 32 secret bytes.
    pub(super) fn hash(&self) -> String {
        bytes_to_hex(&Sha256::digest(&self.bytes[..]))
    }
}

impl std::fmt::Debug for LinkSecret {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("LinkSecret(..)")
    }
}

/// The key codes are hashed with (HMAC-SHA-256). Codes are short: an unkeyed hash of one falls to
/// enumeration from a copy of the table, a keyed one not without the key.
///
/// [`Self::derive`] takes it from the product's master key (no extra secret to manage);
/// [`Self::new`] takes a separate secret kept outside the database. Changing it (rotating the
/// master key included) invalidates outstanding codes only, which live minutes. `Debug` hides
/// it, and it is zeroed on drop.
#[derive(Clone)]
pub struct CodeHashKey(Arc<Zeroizing<[u8; MAX_CODE_HASH_KEY_BYTES]>>);

impl CodeHashKey {
    /// The key derived from `master`: HKDF-SHA256 with the fixed label [`CODE_HASH_KEY_LABEL`].
    /// Every instance of the product derives the same key.
    #[must_use]
    pub fn derive(master: &MasterKey) -> Self {
        let subkey = master.derive_subkey(CODE_HASH_KEY_LABEL);
        Self::padded(&subkey[..])
    }

    /// A key from `secret`, [`MIN_CODE_HASH_KEY_BYTES`] to [`MAX_CODE_HASH_KEY_BYTES`] bytes.
    ///
    /// # Errors
    ///
    /// [`super::VerificationStoreError::InvalidEntry`] for another length.
    pub fn new(secret: &[u8]) -> Result<Self> {
        if !(MIN_CODE_HASH_KEY_BYTES..=MAX_CODE_HASH_KEY_BYTES).contains(&secret.len()) {
            return Err(invalid(
                VerificationField::CodeHashKey,
                VerificationFieldProblem::OutOfRange {
                    min: MIN_CODE_HASH_KEY_BYTES as u64,
                    max: MAX_CODE_HASH_KEY_BYTES as u64,
                },
            ));
        }
        Ok(Self::padded(secret))
    }

    /// The key zero-padded to SHA-256's block, which is how HMAC uses a key of at most one block:
    /// the MAC equals HMAC under the unpadded key, and building it cannot fail.
    fn padded(secret: &[u8]) -> Self {
        let mut block = Zeroizing::new([0_u8; MAX_CODE_HASH_KEY_BYTES]);
        block[..secret.len()].copy_from_slice(secret);
        Self(Arc::new(block))
    }

    /// The stored form of `code` for `purpose` and `subject`: lowercase hex
    /// HMAC-SHA-256 over `code\n<purpose>\n<subject>\n<code>`.
    pub(super) fn hash(
        &self,
        purpose: &VerificationPurpose,
        subject: &VerificationSubject,
        code: &[u8],
    ) -> String {
        let mut mac = <Hmac<Sha256> as KeyInit>::new((&**self.0).into());
        mac.update(b"code\n");
        mac.update(purpose.as_str().as_bytes());
        mac.update(b"\n");
        mac.update(subject.as_str().as_bytes());
        mac.update(b"\n");
        mac.update(code);
        bytes_to_hex(&mac.finalize().into_bytes())
    }
}

impl std::fmt::Debug for CodeHashKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("CodeHashKey(..)")
    }
}

/// A code of `policy`'s digits, uniformly random. Zeroed on drop.
pub(super) fn generate_code(policy: CodePolicy) -> Zeroizing<String> {
    let mut rng = rand::rng();
    let mut code = Zeroizing::new(String::with_capacity(usize::from(MAX_CODE_DIGITS)));
    for _ in 0..policy.digits() {
        code.push(char::from(b'0' + rng.random_range(0..10_u8)));
    }
    code
}

/// A code from `generate` whose hash (by `hash`) is not `previous`, the superseded code's hash:
/// drawn again while it is.
pub(super) fn fresh_code(
    previous: Option<&str>,
    hash: impl Fn(&[u8]) -> String,
    mut generate: impl FnMut() -> Zeroizing<String>,
) -> (String, Zeroizing<String>) {
    loop {
        let code = generate();
        let hashed = hash(code.as_bytes());
        if previous.is_none_or(|previous| !hashes_match(previous, &hashed)) {
            return (hashed, code);
        }
    }
}

/// The code as entered, if it can be a code at all: [`MIN_CODE_DIGITS`] to [`MAX_CODE_DIGITS`]
/// ASCII digits. A malformed input is hashed as this fixed-size dummy instead, so it costs the
/// same and never matches.
pub(super) fn code_input(input: &str) -> Option<&[u8]> {
    let digits = MIN_CODE_DIGITS..=MAX_CODE_DIGITS;
    (u8::try_from(input.len()).is_ok_and(|length| digits.contains(&length))
        && input.bytes().all(|byte| byte.is_ascii_digit()))
    .then_some(input.as_bytes())
}

/// The bytes hashed for a malformed code: never a code (not digits).
pub(super) const MALFORMED_CODE: &[u8; MAX_CODE_DIGITS as usize] = b"xxxxxxxxxx";

/// Compares two stored hashes in time independent of where they differ.
pub(super) fn hashes_match(left: &str, right: &str) -> bool {
    left.len() == right.len()
        && left
            .bytes()
            .zip(right.bytes())
            .fold(0_u8, |difference, (a, b)| difference | (a ^ b))
            == 0
}

/// The fence of one issue of a token: 128 random bits as 32 lowercase hex characters. Issuing
/// again (superseding) gives a new one, so a token found before a re-issue is never consumed
/// after it. Products use it to key what they send for the issue (a mail's idempotency key).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct IssueId(String);

impl IssueId {
    pub(super) fn generate() -> Self {
        let mut bytes = [0_u8; 16];
        rand::rng().fill(&mut bytes[..]);
        Self(bytes_to_hex(&bytes))
    }

    /// An id read back from the table, which only [`Self::generate`] wrote.
    pub(super) const fn stored(id: String) -> Self {
        Self(id)
    }

    /// The 32 lowercase hex characters.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for IssueId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// A random value for a column that must be unique and never matches: the token hash of the
/// placeholder row that ensure-and-lock inserts.
pub(super) fn random_hash() -> String {
    let mut bytes = [0_u8; 32];
    rand::rng().fill(&mut bytes[..]);
    bytes_to_hex(&bytes)
}
