//! Shared validation helpers for Aster services.
//!
//! The crate collects validation routines that were previously repeated in service code, including
//! display text, frontend asset URLs, email handling, usernames and login identifiers, and
//! filename handling. Errors carry a closed
//! [`ValidationErrorKind`], a field label and a log-safe message that never embeds the validated
//! input, so API layers and domain services can decide how to present or translate them and can
//! log them without redaction.
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::unreachable,
        clippy::expect_used,
        clippy::panic,
        clippy::unimplemented,
        clippy::todo
    )
)]

use std::borrow::Cow;

/// Display text and public asset URL validation helpers.
pub mod display;
/// Email validation and normalization helpers.
pub mod email;
/// Email allow/block list normalization and matching helpers.
pub mod email_policy;
/// File and folder name validation helpers.
pub mod filename;
/// Login identifiers: a username or an email address.
pub mod login;
/// Case- and form-insensitive name keys for unique names (feature `name-key`).
#[cfg(feature = "name-key")]
pub mod name_key;
/// Case-insensitive usernames under a product policy.
pub mod username;

/// Result type returned by validation helpers.
pub type Result<T> = std::result::Result<T, ValidationError>;

/// Closed category of a validation failure.
///
/// The set is stable, enumerable through [`ValidationErrorKind::ALL`] and serialized as the
/// snake-case code from [`ValidationErrorKind::as_str`]. Products aggregate, alert and map
/// errors on this value instead of matching message text.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ValidationErrorKind {
    /// The value is empty after normalization.
    Empty,
    /// The value is shorter than the required minimum.
    TooShort,
    /// The value exceeds its byte limit.
    TooLong,
    /// The value contains a control character.
    ControlChar,
    /// The value contains whitespace where none is allowed.
    Whitespace,
    /// The value contains non-ASCII text where only ASCII is allowed.
    NonAscii,
    /// The value contains a character that is never allowed for this field.
    ForbiddenChar,
    /// The value is a reserved name, such as `.`, `..` or a Windows device name.
    ReservedName,
    /// The value does not have the required structure.
    Malformed,
}

impl ValidationErrorKind {
    /// Every kind, in declaration order.
    pub const ALL: [Self; 9] = [
        Self::Empty,
        Self::TooShort,
        Self::TooLong,
        Self::ControlChar,
        Self::Whitespace,
        Self::NonAscii,
        Self::ForbiddenChar,
        Self::ReservedName,
        Self::Malformed,
    ];

    /// Stable snake-case code, identical to the serialized form.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Empty => "empty",
            Self::TooShort => "too_short",
            Self::TooLong => "too_long",
            Self::ControlChar => "control_char",
            Self::Whitespace => "whitespace",
            Self::NonAscii => "non_ascii",
            Self::ForbiddenChar => "forbidden_char",
            Self::ReservedName => "reserved_name",
            Self::Malformed => "malformed",
        }
    }
}

impl std::fmt::Display for ValidationErrorKind {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Error returned when validation fails.
///
/// # Log-safety contract
///
/// `Display` (and therefore `{error}`, `%error` and `to_string()`) and `Debug` never contain the
/// value that was validated. The message is built only from the field label and fixed limits, so
/// `aster_forge_logging::warn!(error = &error as &dyn std::error::Error, "..")` is safe even when
/// the input is personal data such as an email address or domain. Structured fields are
/// available through [`Self::kind`] and [`Self::field`].
///
/// The raw input is carried only when attached explicitly with [`Self::with_input`] and is read
/// only through [`Self::input`]. That accessor exists for UI and administration paths that must
/// show an operator which value was rejected; never log it.
#[derive(Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct ValidationError {
    kind: ValidationErrorKind,
    field: Cow<'static, str>,
    message: Cow<'static, str>,
    input: Option<String>,
}

impl ValidationError {
    /// Creates a validation error for `field`.
    ///
    /// `field` is a label chosen by the caller (for example `"email"`), never the value, and
    /// `message` must not embed the validated value either: both reach `Display`.
    pub fn new(
        kind: ValidationErrorKind,
        field: impl Into<Cow<'static, str>>,
        message: impl Into<Cow<'static, str>>,
    ) -> Self {
        Self {
            kind,
            field: field.into(),
            message: message.into(),
            input: None,
        }
    }

    /// Attaches the rejected input for UI-only presentation.
    ///
    /// The input never appears in `Display` or `Debug`; read it with [`Self::input`] on paths
    /// that show it to the operator who submitted it, and never write it to logs.
    #[must_use]
    pub fn with_input(mut self, input: impl Into<String>) -> Self {
        self.input = Some(input.into());
        self
    }

    /// Returns the failure category.
    #[must_use]
    pub const fn kind(&self) -> ValidationErrorKind {
        self.kind
    }

    /// Returns the label of the field that failed, never its value.
    #[must_use]
    pub fn field(&self) -> &str {
        &self.field
    }

    /// Returns the log-safe failure message, identical to `Display`.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }

    /// Returns the rejected input when it was attached with [`Self::with_input`].
    ///
    /// UI-only: this is the one accessor that can expose personal data. Do not log it.
    #[must_use]
    pub fn input(&self) -> Option<&str> {
        self.input.as_deref()
    }
}

impl std::fmt::Debug for ValidationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ValidationError")
            .field("kind", &self.kind)
            .field("field", &self.field)
            .field("message", &self.message)
            .field("input", &self.input.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

/// The longest submitted text, in bytes, that the email, username and login identifier parsers
/// read: longer input is `TooLong` before it is scanned, trimmed or normalized, so the work an
/// unauthenticated request can cause is bounded whatever it sends.
///
/// The limit is on the spelling, not on the value (an address has at most 254 bytes once
/// normalized), so it leaves room for the longest spelling of a deliverable address:
///
/// - A spelling takes at most 4 bytes per byte of what it stands for. The worst cases are a
///   4-byte compatibility letter for an ASCII one (`U+1D41A` for `a`), and a 2-byte letter written
///   as such a letter and two 2-byte marks.
/// - A domain label can be written as its Unicode form or as its punycode form, so it takes at
///   most 4 bytes per byte of both forms together.
/// - The normalized address has at most 254 bytes, and the ASCII form of its domain at most 253
///   (RFC 1035): 4 × (254 + 253) = 2028 bytes, rounded up to 2 KiB.
///
/// Surrounding whitespace and the invisible characters domain mapping drops (variation selectors)
/// count too: they can be repeated without end, so no limit could allow every such spelling.
pub const MAX_INPUT_BYTES: usize = 2048;

/// Refuses `input` over [`MAX_INPUT_BYTES`], without reading it.
pub(crate) fn check_input_len(field: &'static str, input: &str) -> Result<()> {
    if input.len() > MAX_INPUT_BYTES {
        return Err(ValidationError::new(
            ValidationErrorKind::TooLong,
            field,
            format!("{field} input exceeds {MAX_INPUT_BYTES} bytes"),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
