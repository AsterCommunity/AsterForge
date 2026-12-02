//! Correlation ids that link records written at different times for one event chain.
//!
//! A request writes its own audit entry and may enqueue mail that a background worker delivers
//! (and audits) later. Both sides carry the same [`CorrelationId`] so an operator can follow the
//! chain without copying request data (client IP, user agent, actor) onto the later records.
//!
//! The id is an opaque, bounded token. Its alphabet is restricted so it is safe to store in an
//! indexed column, print in logs and export to CSV without escaping. The alphabet does not stop
//! a caller from encoding personal data (an email local part fits); callers must use
//! [`CorrelationId::generate`] or an opaque upstream request id, never user data.

use std::fmt;

use uuid::Uuid;

/// Maximum correlation id length in bytes (also the width of the database columns that store it).
pub const CORRELATION_ID_MAX_LEN: usize = 64;

/// Reason a value was rejected by [`CorrelationId::parse`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CorrelationIdError {
    /// The value is empty.
    #[error("correlation id must not be empty")]
    Empty,
    /// The value is longer than [`CORRELATION_ID_MAX_LEN`] bytes.
    #[error("correlation id must be at most {CORRELATION_ID_MAX_LEN} bytes")]
    TooLong,
    /// The value contains a byte outside `[A-Za-z0-9._:-]`.
    #[error("correlation id may only contain ASCII letters, digits, '.', '_', ':' and '-'")]
    InvalidCharacter,
}

/// Opaque id shared by the records of one event chain.
///
/// Valid ids are 1 to [`CORRELATION_ID_MAX_LEN`] bytes of `[A-Za-z0-9._:-]`. Products either
/// generate one with [`CorrelationId::generate`] or reuse an existing request id that fits the
/// alphabet (validated with [`CorrelationId::parse`]).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CorrelationId(String);

impl CorrelationId {
    /// Generates a new random correlation id (a hyphenated UUID v4).
    #[must_use]
    pub fn generate() -> Self {
        Self(Uuid::new_v4().to_string())
    }

    /// Validates an existing value as a correlation id.
    ///
    /// The value is used as given: it is not trimmed or case-folded. It is checked before it is
    /// copied, so oversized input is rejected without allocating.
    ///
    /// # Errors
    ///
    /// Returns [`CorrelationIdError`] when the value is empty, too long or contains a character
    /// outside the allowed alphabet.
    pub fn parse(value: &str) -> Result<Self, CorrelationIdError> {
        validate(value)?;
        Ok(Self(value.to_owned()))
    }

    /// Returns the id as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Consumes the id and returns the owned string.
    #[must_use]
    pub fn into_string(self) -> String {
        self.0
    }
}

/// Checks a borrowed value before any allocation, so an oversized input is rejected without
/// being copied.
fn validate(value: &str) -> Result<(), CorrelationIdError> {
    if value.is_empty() {
        return Err(CorrelationIdError::Empty);
    }
    if value.len() > CORRELATION_ID_MAX_LEN {
        return Err(CorrelationIdError::TooLong);
    }
    if !value.bytes().all(is_correlation_id_byte) {
        return Err(CorrelationIdError::InvalidCharacter);
    }
    Ok(())
}

const fn is_correlation_id_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b':' | b'-')
}

impl fmt::Display for CorrelationId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl AsRef<str> for CorrelationId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for CorrelationId {
    type Error = CorrelationIdError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        validate(&value)?;
        Ok(Self(value))
    }
}

impl TryFrom<&str> for CorrelationId {
    type Error = CorrelationIdError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl From<CorrelationId> for String {
    fn from(value: CorrelationId) -> Self {
        value.0
    }
}

#[cfg(test)]
mod tests {
    use super::{CORRELATION_ID_MAX_LEN, CorrelationId, CorrelationIdError};

    #[test]
    fn generated_ids_are_valid_and_distinct() {
        let first = CorrelationId::generate();
        let second = CorrelationId::generate();
        assert_ne!(first, second);
        assert_eq!(CorrelationId::parse(first.as_str()), Ok(first.clone()));
        assert_eq!(first.as_str().len(), 36);
    }

    #[test]
    fn length_boundaries() {
        assert_eq!(CorrelationId::parse(""), Err(CorrelationIdError::Empty));
        assert!(CorrelationId::parse("a").is_ok());
        let max = "a".repeat(CORRELATION_ID_MAX_LEN);
        assert_eq!(
            CorrelationId::parse(&max).map(String::from),
            Ok(max.clone())
        );
        assert_eq!(
            CorrelationId::try_from(max.clone()).map(String::from),
            Ok(max)
        );
        assert_eq!(
            CorrelationId::parse(&"a".repeat(CORRELATION_ID_MAX_LEN + 1)),
            Err(CorrelationIdError::TooLong)
        );
        assert_eq!(
            CorrelationId::try_from("a".repeat(CORRELATION_ID_MAX_LEN + 1)),
            Err(CorrelationIdError::TooLong)
        );
    }

    #[test]
    fn alphabet_is_restricted() {
        assert!(CorrelationId::parse("req-01J9.Z_x:7").is_ok());
        for invalid in [
            " leading",
            "trailing ",
            "in side",
            "tab\t",
            "line\n",
            "cr\r",
            "comma,",
            "quote\"",
            "=SUM(1)",
            "+1",
            "@a",
            "é",
            "ａ",
            "\0",
        ] {
            assert_eq!(
                CorrelationId::parse(invalid),
                Err(CorrelationIdError::InvalidCharacter),
                "{invalid:?} must be rejected"
            );
        }
    }

    #[test]
    fn multibyte_value_over_the_byte_limit_reports_length_first() {
        // 22 three-byte characters are 66 bytes: too long before the alphabet is checked.
        assert_eq!(
            CorrelationId::parse(&"界".repeat(22)),
            Err(CorrelationIdError::TooLong)
        );
    }

    #[test]
    fn conversions_round_trip() {
        let id = CorrelationId::try_from("abc-123").expect("valid id");
        assert_eq!(id.to_string(), "abc-123");
        assert_eq!(id.as_ref(), "abc-123");
        assert_eq!(
            CorrelationId::try_from("abc-123".to_string()).map(CorrelationId::into_string),
            Ok("abc-123".to_string())
        );
    }
}
