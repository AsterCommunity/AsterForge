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
