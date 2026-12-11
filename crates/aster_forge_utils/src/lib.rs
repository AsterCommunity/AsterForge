//! Shared low-level utility helpers for Aster services.
//!
//! This crate holds small, dependency-light helpers that do not belong to a single domain module:
//! settings whose rules are in their types (bounded numbers, on/off switches), formula-safe CSV records, HTTP range/validator handling, checked
//! numeric conversions, path rendering helpers, loopback host detection, UUID/token helpers, RAII
//! cleanup guards, the one wall-clock source ([`time::TimeSource`]), and free text as a store writes
//! it ([`text::FreeText`]). The shared error type is intentionally simple so callers can map
//! it into richer product errors.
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

pub mod avatar;
pub mod backoff;
pub mod csv;
pub mod error;
pub mod fs;
pub mod html;
pub mod http_range;
pub mod http_validators;
pub mod id;
pub mod idempotency_key;
pub mod json;
pub mod net;
pub mod numbers;
pub mod paths;
pub mod raii;
pub mod reverse_dns;
pub mod setting;
#[cfg(unix)]
pub mod state_directory;
pub mod text;
pub mod time;
pub mod url;

/// Result type returned by utility helpers.
pub type Result<T> = std::result::Result<T, UtilsError>;

/// Error type used by generic utility helpers.
///
/// `Display` names the refused field (a label the caller chose) and the rule it broke. It never
/// contains the refused value: URLs can carry credentials and numbers can be user input.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UtilsError {
    /// A URL or an origin was refused.
    #[error("invalid {field}: {problem}")]
    InvalidUrl {
        /// The caller's label for the value, such as `gravatar_base_url`.
        field: &'static str,
        /// The rule the value broke.
        problem: url::UrlProblem,
    },
    /// A number could not be converted, or broke a numeric rule.
    #[error("invalid {field}: {problem}")]
    InvalidNumber {
        /// The caller's label for the value, such as `chunk_size`.
        field: &'static str,
        /// The rule the value broke.
        problem: numbers::NumberProblem,
    },
    /// A configured relative path resolves outside the data base directory.
    #[error("a configured relative path resolves outside the data base directory")]
    PathOutsideBaseDir,
    /// Every generated UUID candidate collided with an existing value.
    #[error("no unique {field} UUID was found in {attempts} attempts")]
    UniqueUuidExhausted {
        /// The caller's label for the value.
        field: &'static str,
        /// How many candidates were tried ([`id::UNIQUE_UUID_MAX_ATTEMPTS`]).
        attempts: usize,
    },
    /// A reverse-DNS identifier was refused.
    #[error("invalid reverse-DNS identifier")]
    ReverseDns(#[from] reverse_dns::ReverseDnsError),
}
