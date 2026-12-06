//! A redacted JSON encode/decode error.
//!
//! `serde_json`'s error messages quote the data they refuse (`invalid type: string "…",
//! expected u64`), so a stored payload, a request body or a broker message would leak through
//! `Display`, `Debug` or an error-chain renderer. Crates that keep a `serde_json::Error` as an
//! error source wrap it in [`JsonCodecError`], which shows only structured facts. It lives here
//! because tasks (payloads and results) and config (reload messages) both need it.

use std::fmt;

use serde_json::error::Category;

/// Whether a [`JsonCodecError`] happened while encoding or decoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JsonDirection {
    /// Serializing a value to JSON.
    Encode,
    /// Parsing JSON into a value.
    Decode,
}

impl JsonDirection {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Encode => "encoding",
            Self::Decode => "decoding",
        }
    }
}

/// A `serde_json` error without its text.
///
/// `Display` and `Debug` show the direction, `serde_json`'s category (syntax, data, EOF or I/O)
/// and the line and column; there is no `source()`. [`Self::serde_error`] returns the raw error
/// for a caller that decides to look at it.
pub struct JsonCodecError {
    direction: JsonDirection,
    raw: serde_json::Error,
}

impl JsonCodecError {
    /// A failure to serialize a value.
    #[must_use]
    pub const fn encode(raw: serde_json::Error) -> Self {
        Self {
            direction: JsonDirection::Encode,
            raw,
        }
    }

    /// A failure to parse JSON.
    #[must_use]
    pub const fn decode(raw: serde_json::Error) -> Self {
        Self {
            direction: JsonDirection::Decode,
            raw,
        }
    }

    /// Whether the failure happened while encoding or decoding.
    #[must_use]
    pub const fn direction(&self) -> JsonDirection {
        self.direction
    }

    /// `serde_json`'s classification of the failure.
    #[must_use]
    pub fn category(&self) -> Category {
        self.raw.classify()
    }

    /// The line of the failure, from 1 (0 when it has no position, such as an I/O error).
    #[must_use]
    pub fn line(&self) -> usize {
        self.raw.line()
    }

    /// The column of the failure, from 1 (0 when it has no position).
    #[must_use]
    pub fn column(&self) -> usize {
        self.raw.column()
    }

    /// The raw `serde_json` error. Never log it: its message may quote payload values.
    #[must_use]
    pub const fn serde_error(&self) -> &serde_json::Error {
        &self.raw
    }

    fn category_name(&self) -> &'static str {
        match self.category() {
            Category::Io => "I/O",
            Category::Syntax => "syntax",
            Category::Data => "data",
            Category::Eof => "end-of-input",
        }
    }
}

impl fmt::Display for JsonCodecError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "JSON {} failed ({} error at line {}, column {})",
            self.direction.as_str(),
            self.category_name(),
            self.line(),
            self.column()
        )
    }
}

impl fmt::Debug for JsonCodecError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("JsonCodecError")
            .field("direction", &self.direction)
            .field("category", &self.category())
            .field("line", &self.line())
            .field("column", &self.column())
            .finish_non_exhaustive()
    }
}

impl std::error::Error for JsonCodecError {}

#[cfg(test)]
mod tests;
