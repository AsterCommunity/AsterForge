//! Logging's own level types; nothing here names a `tracing` type in its public API.

use std::fmt;
use std::str::FromStr;

/// The level of an event or span.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Level {
    /// A Forge-owned invariant broke and there is no caller to return to.
    Error,
    /// Degraded but continuing.
    Warn,
    /// A rare state change an operator wants by default.
    Info,
    /// What was decided and why, per unit of work.
    Debug,
    /// Per-iteration and hot-path detail.
    Trace,
}

impl Level {
    /// The lowercase name used in configuration and `RUST_LOG`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warn => "warn",
            Self::Info => "info",
            Self::Debug => "debug",
            Self::Trace => "trace",
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn from_tracing(level: tracing::Level) -> Self {
        match level {
            tracing::Level::ERROR => Self::Error,
            tracing::Level::WARN => Self::Warn,
            tracing::Level::INFO => Self::Info,
            tracing::Level::DEBUG => Self::Debug,
            tracing::Level::TRACE => Self::Trace,
        }
    }
}

impl fmt::Display for Level {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// The most verbose level a filter lets through, or `off`.
///
/// Configuration spells it in lowercase: `off`, `error`, `warn`, `info`, `debug` or `trace`.
///
/// Levels order from `off` (least verbose) to `trace` (most verbose).
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    serde::Deserialize,
    serde::Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum LevelFilter {
    /// Nothing is logged.
    Off,
    /// Errors only.
    Error,
    /// Warnings and errors.
    Warn,
    /// Info and above, the default.
    #[default]
    Info,
    /// Debug and above.
    Debug,
    /// Everything.
    Trace,
}

impl LevelFilter {
    /// The lowercase name used in configuration and `RUST_LOG`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Error => "error",
            Self::Warn => "warn",
            Self::Info => "info",
            Self::Debug => "debug",
            Self::Trace => "trace",
        }
    }

    pub(crate) const fn to_tracing(self) -> tracing_subscriber::filter::LevelFilter {
        use tracing_subscriber::filter::LevelFilter as Tracing;
        match self {
            Self::Off => Tracing::OFF,
            Self::Error => Tracing::ERROR,
            Self::Warn => Tracing::WARN,
            Self::Info => Tracing::INFO,
            Self::Debug => Tracing::DEBUG,
            Self::Trace => Tracing::TRACE,
        }
    }

    pub(crate) const fn to_log(self) -> log::LevelFilter {
        match self {
            Self::Off => log::LevelFilter::Off,
            Self::Error => log::LevelFilter::Error,
            Self::Warn => log::LevelFilter::Warn,
            Self::Info => log::LevelFilter::Info,
            Self::Debug => log::LevelFilter::Debug,
            Self::Trace => log::LevelFilter::Trace,
        }
    }
}

impl fmt::Display for LevelFilter {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// A level name that is not `off`, `error`, `warn`, `info`, `debug` or `trace`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("`{name}` is not a level; expected off, error, warn, info, debug or trace")]
pub struct UnknownLevel {
    /// The name as written.
    pub name: String,
}

impl FromStr for LevelFilter {
    type Err = UnknownLevel;

    /// Parses a level name, ignoring ASCII case (`RUST_LOG=INFO` is common).
    fn from_str(name: &str) -> Result<Self, Self::Err> {
        [
            Self::Off,
            Self::Error,
            Self::Warn,
            Self::Info,
            Self::Debug,
            Self::Trace,
        ]
        .into_iter()
        .find(|level| level.as_str().eq_ignore_ascii_case(name))
        .ok_or_else(|| UnknownLevel {
            name: name.to_owned(),
        })
    }
}
