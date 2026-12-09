//! Secrets and their hashes: link secrets and the key they are derived with ([`LinkSecret`],
//! [`LinkKey`]), codes and the key they are hashed with ([`CodeHashKey`]), both keys together
//! ([`TokenKeys`]), and the per-issue fence ([`IssueId`]).

use aster_forge_crypto::{HmacSha256Key, MasterKey, bytes_to_hex, sha256_hex};
use data_encoding::BASE64URL_NOPAD;
use rand::RngExt as _;
use zeroize::Zeroizing;

use super::error::{Result, VerificationField, VerificationFieldProblem, invalid};
use super::policy::CodePolicy;
use super::subject::{VerificationPurpose, VerificationSubject};
use aster_forge_utils::setting::Bounds as _;

use crate::shared::setting::CodeDigitsBounds;

/// The fewest digits of a code, for reading entered codes.
#[expect(
    clippy::cast_possible_truncation,
    reason = "CodeDigits is at most 10: it fits usize"
)]
const MIN_CODE_DIGITS: usize = CodeDigitsBounds::MIN as usize;
/// The most digits of a code, for reading entered codes.
#[expect(
    clippy::cast_possible_truncation,
    reason = "CodeDigits is at most 10: it fits usize"
)]
const MAX_CODE_DIGITS: usize = CodeDigitsBounds::MAX as usize;

/// Bytes of a link secret: one HMAC-SHA-256 tag.
const LINK_SECRET_BYTES: usize = 32;
/// Characters of a link secret: 32 bytes as unpadded base64url.
pub const LINK_SECRET_CHARS: usize = 43;

/// The HKDF label [`LinkKey::derive`] uses; versioned, so another derivation is a new label.
pub const LINK_KEY_LABEL: &str = "aster-forge/verification-link/v1";

/// The HKDF label [`CodeHashKey::derive`] uses; versioned, so another derivation is a new label.
pub const CODE_HASH_KEY_LABEL: &str = "aster-forge/verification-code-hash/v1";
/// Fewest bytes of a key given to [`CodeHashKey::new`] or [`LinkKey::new`].
pub const MIN_TOKEN_KEY_BYTES: usize = HmacSha256Key::MIN_BYTES;
/// Most bytes of a key given to [`CodeHashKey::new`] or [`LinkKey::new`]: one SHA-256 block.
pub const MAX_TOKEN_KEY_BYTES: usize = HmacSha256Key::MAX_BYTES;

/// The secret of a link token: HMAC-SHA-256 under the [`LinkKey`] over the purpose, the subject
/// and the issue's random [`IssueId`], as 43 unpadded base64url characters, for the link the
/// product mails. Only its SHA-256 is stored, never the secret or the key, so the table alone
/// (a copy of the database) gives no link: recomputing one needs the key. The same issue gives
/// the same secret, which is how a link is mailed again; a new issue has a new id and so a new
/// secret. `Debug` hides it, and it is zeroed on drop.
#[derive(Clone)]
pub struct LinkSecret {
    bytes: Zeroizing<[u8; LINK_SECRET_BYTES]>,
    encoded: Zeroizing<String>,
}

impl LinkSecret {
    /// The secret of `issue_id`'s link of `purpose` and `subject`: the tag over
    /// `link\n<purpose>\n<subject>\n<issue id>`. No part contains a newline (a reverse-DNS
    /// name, an encoded subject, lowercase hex), so the parts cannot shift into each other.
    pub(super) fn derive(
        key: &LinkKey,
        purpose: &VerificationPurpose,
        subject: &VerificationSubject,
        issue_id: &IssueId,
    ) -> Self {
        let bytes = key.0.mac(&[
            b"link\n",
            purpose.as_str().as_bytes(),
            b"\n",
            subject.as_str().as_bytes(),
            b"\n",
            issue_id.as_str().as_bytes(),
        ]);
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
        sha256_hex(&self.bytes[..])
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
/// it, and it is zeroed on drop ([`HmacSha256Key`]).
#[derive(Clone)]
pub struct CodeHashKey(HmacSha256Key);

impl CodeHashKey {
    /// The key derived from `master`: HKDF-SHA256 with the fixed label [`CODE_HASH_KEY_LABEL`].
    /// Every instance of the product derives the same key.
    #[must_use]
    pub fn derive(master: &MasterKey) -> Self {
        Self(HmacSha256Key::derive(master, CODE_HASH_KEY_LABEL))
    }

    /// A key from `secret`, [`MIN_TOKEN_KEY_BYTES`] to [`MAX_TOKEN_KEY_BYTES`] bytes.
    ///
    /// # Errors
    ///
    /// [`super::VerificationStoreError::InvalidEntry`] for another length.
    pub fn new(secret: &[u8]) -> Result<Self> {
        HmacSha256Key::new(secret).map(Self).ok_or_else(|| {
            invalid(
                VerificationField::CodeHashKey,
                VerificationFieldProblem::OutOfRange {
                    min: MIN_TOKEN_KEY_BYTES as u64,
                    max: MAX_TOKEN_KEY_BYTES as u64,
                },
            )
        })
    }

    /// The stored form of `code` for `purpose` and `subject`: lowercase hex
    /// HMAC-SHA-256 over `code\n<purpose>\n<subject>\n<code>`.
    pub(super) fn hash(
        &self,
        purpose: &VerificationPurpose,
        subject: &VerificationSubject,
        code: &[u8],
    ) -> String {
        self.0.mac_hex(&[
            b"code\n",
            purpose.as_str().as_bytes(),
            b"\n",
            subject.as_str().as_bytes(),
            b"\n",
            code,
        ])
    }
}

impl std::fmt::Debug for CodeHashKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("CodeHashKey(..)")
    }
}

/// The key link secrets are derived with (HMAC-SHA-256, [`LinkSecret`]). The table holds only a
/// link's hash; with this key the store derives the same link again, to mail it again while it
/// is live, and without it nobody can.
///
/// [`Self::derive`] takes it from the product's master key, [`Self::new`] from a separate secret
/// kept outside the database. Changing it (rotating the master key included) ends nothing: an
/// outstanding link still verifies by its stored hash, but it is no longer mailed again, since
/// the derived secret no longer matches; the next request issues a new one. `Debug` hides it,
/// and it is zeroed on drop ([`HmacSha256Key`]).
#[derive(Clone)]
pub struct LinkKey(HmacSha256Key);

impl LinkKey {
    /// The key derived from `master`: HKDF-SHA256 with the fixed label [`LINK_KEY_LABEL`]. Every
    /// instance of the product derives the same key.
    #[must_use]
    pub fn derive(master: &MasterKey) -> Self {
        Self(HmacSha256Key::derive(master, LINK_KEY_LABEL))
    }

    /// A key from `secret`, [`MIN_TOKEN_KEY_BYTES`] to [`MAX_TOKEN_KEY_BYTES`] bytes.
    ///
    /// # Errors
    ///
    /// [`super::VerificationStoreError::InvalidEntry`] for another length.
    pub fn new(secret: &[u8]) -> Result<Self> {
        HmacSha256Key::new(secret).map(Self).ok_or_else(|| {
            invalid(
                VerificationField::LinkKey,
                VerificationFieldProblem::OutOfRange {
                    min: MIN_TOKEN_KEY_BYTES as u64,
                    max: MAX_TOKEN_KEY_BYTES as u64,
                },
            )
        })
    }
}

impl std::fmt::Debug for LinkKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("LinkKey(..)")
    }
}

/// The two keys of a [`super::VerificationTokenStore`]: codes are hashed with the
/// [`CodeHashKey`], links derived with the [`LinkKey`].
#[derive(Clone, Debug)]
pub struct TokenKeys {
    code: CodeHashKey,
    link: LinkKey,
}

impl TokenKeys {
    /// Both keys derived from `master` ([`CodeHashKey::derive`], [`LinkKey::derive`]).
    #[must_use]
    pub fn derive(master: &MasterKey) -> Self {
        Self::new(CodeHashKey::derive(master), LinkKey::derive(master))
    }

    /// Two keys given separately.
    #[must_use]
    pub const fn new(code: CodeHashKey, link: LinkKey) -> Self {
        Self { code, link }
    }

    pub(super) fn into_parts(self) -> (CodeHashKey, LinkKey) {
        (self.code, self.link)
    }
}

/// A code of `policy`'s digits, uniformly random. Zeroed on drop.
pub(super) fn generate_code(policy: CodePolicy) -> Zeroizing<String> {
    let mut rng = rand::rng();
    let mut code = Zeroizing::new(String::with_capacity(MAX_CODE_DIGITS));
    for _ in 0..policy.digits().get::<u32>() {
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
        if previous.is_none_or(|previous| {
            !aster_forge_crypto::constant_time_eq(previous.as_bytes(), hashed.as_bytes())
        }) {
            return (hashed, code);
        }
    }
}

/// The code as entered, if it can be a code at all: [`MIN_CODE_DIGITS`] to [`MAX_CODE_DIGITS`]
/// ASCII digits. A malformed input is hashed as this fixed-size dummy instead, so it costs the
/// same and never matches.
pub(super) fn code_input(input: &str) -> Option<&[u8]> {
    ((MIN_CODE_DIGITS..=MAX_CODE_DIGITS).contains(&input.len())
        && input.bytes().all(|byte| byte.is_ascii_digit()))
    .then_some(input.as_bytes())
}

/// The bytes hashed for a malformed code: never a code (not digits).
pub(super) const MALFORMED_CODE: &[u8; MAX_CODE_DIGITS] = b"xxxxxxxxxx";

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
