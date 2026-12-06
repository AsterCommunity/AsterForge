//! The logging facade for Aster services: the only logging API Forge crates use, the outputs a
//! product selects once, and the `[logging]` section that configures them.
//!
//! # Logging
//!
//! ```
//! use aster_forge_logging::{debug, warn};
//!
//! # let (max_connections, mail_outbox_id, error) = (8_u32, 7_i64, std::io::Error::other("refused"));
//! debug!(backend = "sqlite", max_connections, "SQLite PRAGMAs applied");
//! warn!(mail_outbox_id, error = &error as &dyn std::error::Error, "mail delivery failed; scheduled retry");
//! ```
//!
//! - [`error!`], [`warn!`], [`info!`], [`debug!`] and [`trace!`]: fields (`name = value`,
//!   `name = %display`, `name = ?debug`, or the shorthand `name`, `%name`, `?name`), then a
//!   string-literal message without `{` or `}`. The target is the calling module.
//! - [`span!`] builds a [`Span`] for a unit of work; [`Instrument`] attaches it to a future and
//!   [`Span::enter`] to synchronous code; [`record!`] fills a field declared `name = _`.
//! - An error is a field of its own, `error = &e as &dyn std::error::Error`, never `%e`: the
//!   outputs then write its source chain too (`error.sources`), which `Display` alone drops.
//! - [`enabled!`] guards work done only for logging.
//! - [`Sensitive`] holds a secret or personal value; it has no `Display` and is not a field value.
//! - [`fields`] lists the shared field names; the macros refuse a name on its denylist and a
//!   message with a placeholder at compile time.
//!
//! The macros expand to `tracing`, which stays the internal event bus: third-party crates that
//! emit through `tracing` (sea-orm, sqlx, actix) arrive on it directly. `log`-only crates
//! (reqwest, rustls) arrive through the `tracing-log` bridge where Forge installs it: with the
//! `fmt` outputs and with a `log` output given `LogTarget::Logger`. With `LogTarget::Installed`
//! Forge installs no bridge, so `log`-only crates write straight to the product's installed
//! logger, without Forge's target filter or span context. A disabled level evaluates no field
//! expression and costs what a direct `tracing` call costs. This crate does not re-export
//! `tracing`; replacing it later changes only this crate.
//!
//! # Levels
//!
//! Forge spends the product's INFO budget, so the default for a new event is DEBUG:
//!
//! | Level | When |
//! | --- | --- |
//! | ERROR | A Forge-owned invariant broke or data is at risk, and there is no caller to return to. |
//! | WARN | Degraded but continuing: a fallback taken, a background retry, a lost claim. Edge-triggered when a request can cause it. |
//! | INFO | A rare state change an operator wants by default: O(1) per process or outage, only when something changed. |
//! | DEBUG | What was decided and why, a few events per unit of work. |
//! | TRACE | Per-iteration, per-phase and hot-path detail. |
//!
//! A failure Forge returns is not also logged at WARN or ERROR: the caller decides. Forge logs at
//! WARN or ERROR only what it swallows.
//!
//! # Outputs
//!
//! [`Logging`] installs one level filter and one layer per configured output. The product selects
//! the outputs by cargo feature; Forge crates depend on this crate with `default-features = false`.
//!
//! | Feature | Output |
//! | --- | --- |
//! | `fmt` (default) | text or JSON to stdout or a rotating file, written by a non-blocking worker |
//! | `log` | every event, with its span scope, forwarded to a `log::Log` such as `fast_log` (`LogTarget`) |
//! | `test-support` | `test_support::CapturedLogs`, scoped capture for tests |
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

#[doc(hidden)]
pub mod __private;
mod config;
pub mod fields;
mod filter;
mod init;
mod level;
mod macros;
mod output;
mod sensitive;
mod span;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
#[cfg(any(test, feature = "log", feature = "test-support"))]
mod visit;

pub use config::{
    DEFAULT_RETENTION, LogFormat, LoggingConfig, LoggingConfigError, ModulePathProblem,
    OutputConfig, Retention, Rotation,
};
pub use filter::{DirectiveProblem, RustLogError};
pub use init::{Logging, LoggingGuard, LoggingInitError};
pub use level::{Level, LevelFilter, UnknownLevel};
#[cfg(feature = "log")]
pub use output::log::LogTarget;
pub use sensitive::Sensitive;
pub use span::{Entered, Instrument, Instrumented, Span, WithDispatch};
