//! TOTP (RFC 6238): secrets, codes, the skew window and the provisioning URI.

use hmac::{Hmac, KeyInit as _, Mac as _};
use sha1::Sha1;
use zeroize::Zeroizing;

/// Seconds per TOTP step.
pub const TOTP_STEP_SECONDS: i64 = 30;
/// Digits per TOTP code.
pub const TOTP_DIGITS: usize = 6;
/// Steps accepted on either side of the current one.
pub const TOTP_SKEW_STEPS: i64 = 1;
/// Bytes in a generated TOTP secret (160 bits, the HMAC-SHA1 output size).
pub const TOTP_SECRET_BYTES: usize = 20;
/// Shortest stored TOTP secret accepted (128 bits).
pub const MIN_TOTP_SECRET_BYTES: usize = 16;
/// Longest stored TOTP secret accepted.
pub const MAX_TOTP_SECRET_BYTES: usize = 64;

/// A TOTP time step: unix seconds divided by [`TOTP_STEP_SECONDS`], so never negative. The
/// replay marker of an active secret is the latest step accepted for it; see
/// [`MfaStore::adopt_totp_secret_in`](super::MfaStore::adopt_totp_secret_in).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TotpStep(i64);

impl TotpStep {
    /// The step `step`; `None` when it is negative (before the epoch).
    #[must_use]
    pub const fn new(step: i64) -> Option<Self> {
        if step < 0 { None } else { Some(Self(step)) }
    }

    /// The step containing `unix_seconds`; `None` before the epoch.
    #[must_use]
    pub const fn containing(unix_seconds: i64) -> Option<Self> {
        Self::new(unix_seconds.div_euclid(TOTP_STEP_SECONDS))
    }

    /// The step number.
    #[must_use]
    pub const fn get(self) -> i64 {
        self.0
    }
}

/// A TOTP secret. `Debug` never shows it, and its memory is zeroed on drop.
pub(crate) struct TotpSecret(Zeroizing<Vec<u8>>);

impl TotpSecret {
    /// A new random secret of [`TOTP_SECRET_BYTES`] from the operating system's generator.
    pub(crate) fn generate() -> Self {
        use rand::RngExt as _;
        let mut bytes = Zeroizing::new(vec![0_u8; TOTP_SECRET_BYTES]);
        rand::rng().fill(&mut bytes[..]);
        Self(bytes)
    }

    /// A stored secret, or `None` for a length outside
    /// [`MIN_TOTP_SECRET_BYTES`]`..=`[`MAX_TOTP_SECRET_BYTES`].
    pub(crate) fn from_bytes(bytes: &[u8]) -> Option<Self> {
        (MIN_TOTP_SECRET_BYTES..=MAX_TOTP_SECRET_BYTES)
            .contains(&bytes.len())
            .then(|| Self(Zeroizing::new(bytes.to_vec())))
    }

    /// The raw bytes, to seal.
    pub(crate) fn expose_bytes(&self) -> &[u8] {
        &self.0
    }

    /// The secret as unpadded RFC 4648 base32, for the enrolment screen.
    pub(crate) fn to_base32(&self) -> Zeroizing<String> {
        Zeroizing::new(data_encoding::BASE32_NOPAD.encode(&self.0))
    }

    /// The code of `step` (RFC 4226 dynamic truncation, six digits).
    fn code_at(&self, step: u64) -> Option<Zeroizing<String>> {
        let mut mac = Hmac::<Sha1>::new_from_slice(&self.0).ok()?;
        mac.update(&step.to_be_bytes());
        let digest = mac.finalize().into_bytes();
        let offset = usize::from(digest[digest.len() - 1] & 0x0f);
        let binary = u32::from_be_bytes([
            digest[offset] & 0x7f,
            digest[offset + 1],
            digest[offset + 2],
            digest[offset + 3],
        ]);
        Some(Zeroizing::new(format!("{:06}", binary % 1_000_000)))
    }

    /// The code for the step containing `now_unix`: test and fixture support, not a
    /// verification path.
    #[cfg(test)]
    pub(crate) fn code_for_time(&self, now_unix: i64) -> Option<String> {
        let step = u64::try_from(now_unix.checked_div_euclid(TOTP_STEP_SECONDS)?).ok()?;
        self.code_at(step).map(|code| code.to_string())
    }
}

impl std::fmt::Debug for TotpSecret {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("TotpSecret(..)")
    }
}

/// A TOTP code as typed: whitespace anywhere is ignored, and anything that is not then exactly
/// [`TOTP_DIGITS`] ASCII digits is not a code. `None` never reaches the store or the crypto.
///
/// The digits go into a fixed buffer and parsing stops at the first character that is neither
/// whitespace nor a digit, or at a seventh digit: an oversized input is never copied.
pub(crate) fn parse_code(input: &str) -> Option<Zeroizing<[u8; TOTP_DIGITS]>> {
    parse_code_chars(input.chars())
}

/// [`parse_code`] over any characters; reads no further than it must.
pub(crate) fn parse_code_chars(
    characters: impl IntoIterator<Item = char>,
) -> Option<Zeroizing<[u8; TOTP_DIGITS]>> {
    let mut code = Zeroizing::new([0_u8; TOTP_DIGITS]);
    let mut digits = 0;
    for character in characters {
        if character.is_whitespace() {
            continue;
        }
        if !character.is_ascii_digit() || digits == TOTP_DIGITS {
            return None;
        }
        code[digits] = u8::try_from(character).ok()?;
        digits += 1;
    }
    (digits == TOTP_DIGITS).then_some(code)
}

/// The step `code` is accepted for within [`TOTP_SKEW_STEPS`] of the step containing
/// `now_unix`, if any: the **latest** matching step when the code matches several (two steps of
/// one secret can share six digits). The store records that step as spent, so the same digits
/// cannot be accepted again for a later step of the window once the window moves (RFC 6238
/// §5.2: one code per step, and steps only move forward). Every step of the window is computed
/// and compared in constant time.
///
/// Residual risk, accepted: when the code matches only the earlier of two steps that share six
/// digits, and the later one is outside the window, that earlier step is spent; once the window
/// reaches the later step, the same digits are accepted for it. Telling those digits apart from a
/// correct guess for the later step is impossible, and they are exactly as likely (one in a
/// million per attempt), so this is a guess, not a replay; the attempt budget bounds guesses.
pub(crate) fn matching_step(secret: &TotpSecret, code: &[u8], now_unix: i64) -> Option<i64> {
    if now_unix < 0 {
        return None;
    }
    let current = now_unix / TOTP_STEP_SECONDS;
    (current.saturating_sub(TOTP_SKEW_STEPS)..=current.saturating_add(TOTP_SKEW_STEPS))
        .filter(|step| *step >= 0)
        .filter(|step| {
            u64::try_from(*step)
                .ok()
                .and_then(|step| secret.code_at(step))
                .is_some_and(|candidate| constant_time_eq(candidate.as_bytes(), code))
        })
        .max()
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .fold(0_u8, |difference, (a, b)| difference | (a ^ b))
            == 0
}

/// Everything but the RFC 3986 unreserved characters (`A-Z a-z 0-9 - . _ ~`) is
/// percent-encoded in a label, the encoding `AsterDrive`'s URIs already use.
const LABEL: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// The parameters after the secret and issuer, spelled out from the constants below.
const URI_PARAMETERS: &str = "&algorithm=SHA1&digits=6&period=30";
const _: () = assert!(TOTP_DIGITS == 6 && TOTP_STEP_SECONDS == 30);

/// The `otpauth://totp/` URI an authenticator app enrols from (Key URI Format): the issuer and
/// account labels percent-encoded, and SHA-1, six digits and 30-second steps spelled out.
/// Contains the secret: show it once, never log it. Its full length is reserved before the
/// secret is written, so the buffer never grows and leaves no copy of the secret behind.
pub(crate) fn provisioning_uri(
    secret: &TotpSecret,
    issuer: &str,
    account: &str,
) -> Zeroizing<String> {
    let mut uri = Zeroizing::new(String::with_capacity(provisioning_uri_len(
        secret, issuer, account,
    )));
    write_provisioning_uri(&mut uri, secret, issuer, account);
    uri
}

const URI_PREFIX: &str = "otpauth://totp/";
const URI_SECRET: &str = "?secret=";
const URI_ISSUER: &str = "&issuer=";

/// The exact length of [`provisioning_uri`]'s result, reserved before anything is written.
pub(crate) fn provisioning_uri_len(secret: &TotpSecret, issuer: &str, account: &str) -> usize {
    use percent_encoding::utf8_percent_encode;
    let issuer_len: usize = utf8_percent_encode(issuer, LABEL).map(str::len).sum();
    let account_len: usize = utf8_percent_encode(account, LABEL).map(str::len).sum();
    URI_PREFIX.len()
        + issuer_len
        + 1
        + account_len
        + URI_SECRET.len()
        + data_encoding::BASE32_NOPAD.encode_len(secret.0.len())
        + URI_ISSUER.len()
        + issuer_len
        + URI_PARAMETERS.len()
}

/// Appends the URI to `uri`, which must already hold [`provisioning_uri_len`] spare bytes so no
/// write reallocates it.
pub(crate) fn write_provisioning_uri(
    uri: &mut String,
    secret: &TotpSecret,
    issuer: &str,
    account: &str,
) {
    use percent_encoding::utf8_percent_encode;
    let issuer = utf8_percent_encode(issuer, LABEL);
    uri.push_str(URI_PREFIX);
    uri.extend(issuer.clone());
    uri.push(':');
    uri.extend(utf8_percent_encode(account, LABEL));
    uri.push_str(URI_SECRET);
    data_encoding::BASE32_NOPAD.encode_append(&secret.0, uri);
    uri.push_str(URI_ISSUER);
    uri.extend(issuer);
    uri.push_str(URI_PARAMETERS);
}
