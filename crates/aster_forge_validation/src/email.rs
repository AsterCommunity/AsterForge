//! Email validation and normalization.
//!
//! [`NormalizedEmail`](crate::email::NormalizedEmail) is the one canonical form of an address.
//! Accounts store it, lookups, cooldowns and login backoff key on it, and ownership is decided
//! by it. [`validate_email`](crate::email::validate_email) only checks the structure of an
//! already normalized value. The specification and its example table are frozen in
//! AsterForge#157; the tests in this crate are driven from that table.
//!
//! # Persistence contract
//!
//! A normalized address is stored and compared as an account key, so the mapping that produces
//! it is part of the persistence contract. The NFC steps use the crate's one `icu_normalizer`
//! (see `name_key`'s "Stability"); the domain's UTS 46 mapping is the `idna` crate's. Upgrading
//! `idna` (or the Unicode data it maps with) can change how an existing address normalizes, so
//! it is a persistence-contract change: assess and migrate stored addresses before adopting it,
//! never a silent dependency upgrade.
//!
//! The allow and block lists of addresses and domains are [`policy`](crate::email::policy).

/// Email allow/block list normalization and matching helpers.
pub mod policy;

use crate::text::is_format_char;
use crate::{Result, ValidationError, ValidationErrorKind, check_input_len};

const FIELD: &str = "email";

/// The structure rule an address broke. Every rule is `Malformed`: callers classify by the kind,
/// and the message tells a person what to change.
fn malformed(rule: &'static str) -> ValidationError {
    ValidationError::new(ValidationErrorKind::Malformed, FIELD, rule)
}

const ONE_AT: &str = "email must contain exactly one @";
const LOCAL_EMPTY: &str = "email local part is empty";
const DOMAIN_EMPTY: &str = "email domain is empty";
const DOMAIN_WITHOUT_DOT: &str = "email domain must contain a dot";
const DOMAIN_LABEL_EMPTY: &str = "email domain has an empty label";
const DOMAIN_INVALID: &str = "email domain is not a valid domain name";

fn format_char() -> ValidationError {
    ValidationError::new(
        ValidationErrorKind::ForbiddenChar,
        FIELD,
        "email must not contain invisible formatting characters",
    )
}

fn control_char() -> ValidationError {
    ValidationError::new(
        ValidationErrorKind::ControlChar,
        FIELD,
        "email must not contain control characters",
    )
}

/// Validates a normalized email address using Aster's lightweight email rules.
///
/// # Errors
///
/// Returns an error when the address exceeds 254 bytes, does not contain exactly one `@`, has an
/// empty local or domain part, has no dot in its domain, or has an empty domain label (a leading,
/// trailing or doubled dot: `example.com.` would otherwise escape an exact `example.com` policy
/// entry and register a second spelling of one address). Each of these structure rules is
/// `Malformed` with a message of its own, which names the rule and never the address.
pub fn validate_email(email: &str) -> Result<()> {
    if email.len() > 254 {
        return Err(ValidationError::new(
            ValidationErrorKind::TooLong,
            FIELD,
            "email exceeds 254 bytes",
        ));
    }
    if email.chars().any(char::is_control) {
        return Err(control_char());
    }
    let Some((local, domain)) = email
        .split_once('@')
        .filter(|(_, domain)| !domain.contains('@'))
    else {
        return Err(malformed(ONE_AT));
    };
    if local.is_empty() {
        return Err(malformed(LOCAL_EMPTY));
    }
    if domain.is_empty() {
        return Err(malformed(DOMAIN_EMPTY));
    }
    if !domain.contains('.') {
        return Err(malformed(DOMAIN_WITHOUT_DOT));
    }
    if domain.split('.').any(str::is_empty) {
        return Err(malformed(DOMAIN_LABEL_EMPTY));
    }
    Ok(())
}

/// `text` folded as [`NormalizedEmail::parse`] folds an address (steps 3 to 5: NFC, ASCII
/// letters lowercased, NFC again), for comparing a fragment of an address with stored ones (a
/// search term). It neither trims nor validates. The domain's own case mapping (UTS46) is not
/// applied: a fragment may not be a domain.
///
/// ```
/// use aster_forge_validation::email::fold_like_email;
/// assert_eq!(fold_like_email("Bob@EXAMPLE"), "bob@example");
/// assert_eq!(fold_like_email("\u{c9}lan"), "\u{c9}lan", "non-ASCII letters keep their case");
/// assert_eq!(fold_like_email("E\u{301}"), "\u{c9}", "composed");
/// ```
#[must_use]
pub fn fold_like_email(text: &str) -> String {
    let lowered = crate::unicode::nfc(text).to_ascii_lowercase();
    crate::unicode::nfc(&lowered).into_owned()
}

/// An email address in its one canonical form.
///
/// [`parse`](Self::parse) refuses input over [`MAX_INPUT_BYTES`](crate::MAX_INPUT_BYTES) without
/// reading it, then applies, in order:
///
/// 1. Reject control characters and invisible format characters (Unicode category Cf, such as
///    zero-width spaces and bidi controls). This runs before trimming, so a trailing newline is
///    rejected rather than trimmed.
/// 2. Trim surrounding whitespace.
/// 3. Compose to NFC.
/// 4. Lowercase ASCII letters only. Non-ASCII letters in the local part keep their case:
///    `é@x.com` and `É@x.com` are different addresses (the domain is case-mapped in step 6). Folding ASCII case deliberately deviates from RFC 5321 §2.4, which
///    makes the local part case sensitive, in line with common practice.
/// 5. Compose to NFC again: lowercasing can make a sequence composable (`J` + U+030C has no
///    precomposed form, `j` + U+030C does).
/// 6. Split at the last `@`. The local part is rejected when it contains compatibility
///    characters (its NFKC form differs), such as fullwidth letters, ligatures or superscripts:
///    RFC 6532 §3.1 says NFKC SHOULD NOT be applied, and keeping them would allow look-alike
///    addresses. The domain is mapped with UTS46 (case, fullwidth and punycode spellings
///    collapse) and kept in its Unicode form; a punycode domain whose decoded form contains a
///    format character (such as a ZWJ) is rejected like one submitted in Unicode, so every
///    normalized value parses back unchanged.
/// 7. Check the structure with [`validate_email`].
///
/// No provider-specific rules are applied: `+tag` suffixes and dots are kept. Parsing a
/// normalized address returns it unchanged. Parse submitted addresses once at the boundary and
/// pass this type inward, so an unnormalized address cannot reach a comparison; the column it
/// is stored in must compare bytes exactly. `Debug` hides the address.
///
/// The UTS 46 domain mapping is the `idna` crate's: upgrading it is a persistence-contract
/// change (see the module documentation).
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct NormalizedEmail(String);

impl NormalizedEmail {
    /// Normalizes and validates `input`.
    ///
    /// # Errors
    ///
    /// A `TooLong` error for input over [`MAX_INPUT_BYTES`](crate::MAX_INPUT_BYTES); a
    /// `ControlChar` error for control characters; a `ForbiddenChar` error for invisible
    /// format characters or compatibility characters in the local part; a `Malformed` error for
    /// a missing `@` or a domain UTS46 rejects; otherwise as [`validate_email`].
    pub fn parse(input: &str) -> Result<Self> {
        check_input_len(FIELD, input)?;
        if input.chars().any(char::is_control) {
            return Err(control_char());
        }
        if input.chars().any(is_format_char) {
            return Err(format_char());
        }
        let folded = fold_like_email(input.trim());
        let (local, domain) = folded.rsplit_once('@').ok_or_else(|| malformed(ONE_AT))?;
        if !crate::unicode::is_nfkc(local) {
            return Err(ValidationError::new(
                ValidationErrorKind::ForbiddenChar,
                FIELD,
                "email local part must not contain compatibility characters",
            ));
        }
        let normalized = format!("{local}@{}", unicode_domain(domain)?);
        validate_email(&normalized)?;
        Ok(Self(normalized))
    }

    /// The domain in its ASCII (IDNA/punycode) form, for comparing against domain lists
    /// whatever form either side was written in.
    ///
    /// # Errors
    ///
    /// As [`ascii_domain`].
    pub fn ascii_domain(&self) -> Result<String> {
        ascii_domain(self.domain())
    }

    /// The address.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The domain, after the last `@`, in its Unicode form.
    #[must_use]
    pub fn domain(&self) -> &str {
        self.0.rsplit_once('@').map_or("", |(_, domain)| domain)
    }

    /// The address as an owned string.
    #[must_use]
    pub fn into_string(self) -> String {
        self.0
    }
}

impl std::fmt::Debug for NormalizedEmail {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("NormalizedEmail(..)")
    }
}

/// The UTS46-mapped Unicode form of an email domain. Decoding punycode can produce format
/// characters the raw input could not contain; they are rejected with the same error.
fn unicode_domain(domain: &str) -> Result<String> {
    let (unicode, result) = idna::domain_to_unicode(domain);
    match result {
        Ok(()) if unicode.chars().any(is_format_char) => Err(format_char()),
        Ok(()) if !unicode.is_empty() => Ok(unicode),
        _ if domain.is_empty() => Err(malformed(DOMAIN_EMPTY)),
        _ => Err(malformed(DOMAIN_INVALID)),
    }
}

/// A domain in its ASCII (IDNA/punycode) form, lowercased: `bücher.example` and
/// `xn--bcher-kva.example` give the same value.
///
/// # Errors
///
/// Returns a `TooLong` error for input over [`MAX_INPUT_BYTES`](crate::MAX_INPUT_BYTES) and a
/// `Malformed` error for a domain IDNA rejects.
pub fn ascii_domain(domain: &str) -> Result<String> {
    check_input_len("domain", domain)?;
    idna::domain_to_ascii(domain.trim())
        .ok()
        .filter(|ascii| !ascii.is_empty())
        .ok_or_else(|| {
            ValidationError::new(ValidationErrorKind::Malformed, "domain", "invalid domain")
        })
}

#[cfg(test)]
mod tests;
