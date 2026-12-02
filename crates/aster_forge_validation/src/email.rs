//! Email validation and normalization helpers.
//!
//! The helpers implement Aster's lightweight email contract: trim and lowercase values, reject
//! obviously malformed addresses, and keep the behavior independent from any account or identity
//! provider model.

use crate::{Result, ValidationError, ValidationErrorKind};

const FIELD: &str = "email";

fn malformed() -> ValidationError {
    ValidationError::new(
        ValidationErrorKind::Malformed,
        FIELD,
        "invalid email format",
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
/// empty local or domain part, or has no dot in its domain.
pub fn validate_email(email: &str) -> Result<()> {
    if email.chars().any(char::is_control) {
        return Err(control_char());
    }
    if email.len() > 254 {
        return Err(ValidationError::new(
            ValidationErrorKind::TooLong,
            FIELD,
            "email exceeds 254 bytes",
        ));
    }
    if email.matches('@').count() != 1 {
        return Err(malformed());
    }
    let Some((local, domain)) = email.split_once('@') else {
        return Err(malformed());
    };
    if local.is_empty() || domain.is_empty() || !domain.contains('.') {
        return Err(malformed());
    }
    Ok(())
}

/// Trims and lowercases an email address, then validates it.
///
/// # Errors
///
/// Returns an error when the normalized address fails [`validate_email`].
pub fn normalize_email(email: &str) -> Result<String> {
    if email.chars().any(char::is_control) {
        return Err(control_char());
    }
    let normalized = email.trim().to_ascii_lowercase();
    validate_email(&normalized)?;
    Ok(normalized)
}

/// An email address in its one canonical form: no control or invisible
/// formatting characters (Unicode category Cf, such as zero-width spaces),
/// trimmed and ASCII case folded, then composed to Unicode NFC and validated
/// ([`normalize_email`]). It is the form accounts store, cooldowns and login
/// backoff key on, and ownership is decided by. Parse submitted addresses
/// once at the boundary and pass this type inward, so an unnormalized
/// address cannot reach a comparison; the column it is stored in must
/// compare bytes exactly. `Debug` hides the address.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct NormalizedEmail(String);

impl NormalizedEmail {
    /// Normalizes and validates `input`. Parsing an already normalized
    /// address returns it unchanged.
    ///
    /// # Errors
    ///
    /// A `ControlChar` error for control characters, a `ForbiddenChar` error
    /// for invisible formatting characters, otherwise as [`normalize_email`].
    pub fn parse(input: &str) -> Result<Self> {
        use unicode_normalization::UnicodeNormalization as _;
        if input.chars().any(char::is_control) {
            return Err(control_char());
        }
        if input.chars().any(is_format_char) {
            return Err(ValidationError::new(
                ValidationErrorKind::ForbiddenChar,
                FIELD,
                "email must not contain invisible formatting characters",
            ));
        }
        // Composed last: ASCII lowercasing can make a sequence composable
        // (`J` + caron has no precomposed form, `j` + caron does), and NFC
        // never yields ASCII capitals, so the result parses back unchanged.
        let composed: String = input.trim().to_ascii_lowercase().nfc().collect();
        normalize_email(&composed).map(Self)
    }

    /// The domain in its ASCII (IDNA/punycode) form, for comparing against
    /// domain lists whatever form either side was written in.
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

    /// The domain, after the last `@`.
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

/// A domain in its ASCII (IDNA/punycode) form, lowercased: `bücher.example`
/// and `xn--bcher-kva.example` give the same value.
///
/// # Errors
///
/// Returns a `Malformed` error for a domain IDNA rejects.
pub fn ascii_domain(domain: &str) -> Result<String> {
    idna::domain_to_ascii(domain.trim())
        .ok()
        .filter(|ascii| !ascii.is_empty())
        .ok_or_else(|| {
            ValidationError::new(ValidationErrorKind::Malformed, "domain", "invalid domain")
        })
}

/// Unicode format characters (category Cf): invisible, so two addresses
/// that differ only by them look identical.
const fn is_format_char(c: char) -> bool {
    matches!(
        c as u32,
        0xAD | 0x600..=0x605
            | 0x61C
            | 0x6DD
            | 0x70F
            | 0x890..=0x891
            | 0x8E2
            | 0x180E
            | 0x200B..=0x200F
            | 0x202A..=0x202E
            | 0x2060..=0x2064
            | 0x2066..=0x206F
            | 0xFEFF
            | 0xFFF9..=0xFFFB
            | 0x110BD
            | 0x110CD
            | 0x13430..=0x1343F
            | 0x1BCA0..=0x1BCA3
            | 0x1D173..=0x1D17A
            | 0xE0001
            | 0xE0020..=0xE007F
    )
}

/// Returns the lowercased domain portion of an email address.
///
/// # Errors
///
/// Returns an error when `email` cannot be normalized as a valid address or has no `@` separator.
pub fn email_domain(email: &str) -> Result<String> {
    let normalized = normalize_email(email)?;
    normalized
        .rsplit_once('@')
        .map(|(_, domain)| domain.to_ascii_lowercase())
        .ok_or_else(malformed)
}

#[cfg(test)]
mod tests {
    use super::{email_domain, normalize_email, validate_email};

    #[test]
    fn email_rejects_control_characters_before_normalization() {
        for email in [
            "alice\n@example.com",
            "alice@example.com\r\n",
            "a\0b@example.com",
            "a\u{85}b@example.com",
        ] {
            assert!(normalize_email(email).is_err());
            assert!(validate_email(email).is_err());
        }
    }

    #[test]
    fn validate_email_requires_exactly_one_at_separator() {
        assert!(validate_email("alice@example.com").is_ok());
        assert!(validate_email("alice@@example.com").is_err());
        assert!(validate_email("alice@example@com").is_err());
        assert!(validate_email("alice.example.com").is_err());
        assert!(validate_email("@example.com").is_err());
        assert!(validate_email("alice@").is_err());
    }

    #[test]
    fn email_helpers_keep_existing_normalization_contract() {
        assert_eq!(
            normalize_email(" Alice@Example.COM ").unwrap(),
            "alice@example.com"
        );
        assert_eq!(email_domain("alice@Example.COM").unwrap(), "example.com");
    }

    #[test]
    fn validate_email_rejects_missing_domain_dot_and_overlong_values() {
        assert!(validate_email("alice@example").is_err());
        assert!(validate_email("alice@.").is_ok());

        let long_local = "a".repeat(245);
        let too_long = format!("{long_local}@example.com");
        assert!(too_long.len() > 254);
        assert!(validate_email(&too_long).is_err());
    }
}
