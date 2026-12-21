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
//!   An error whose text Forge does not control (a product's error, third-party or provider
//!   text) is `error = ?EscapedChain::new(&e)` instead, which escapes every link of the chain so
//!   it cannot forge log lines ([`EscapedChain`]).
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
//! Products set the levels, usually `info` with no per-target directives, so every Forge INFO line
//! lands in the operator's default output. Forge spends that budget sparingly (#294):
//!
//! | # | Rule |
//! | --- | --- |
//! | P1 | **Return or log, never both.** A failure Forge returns (`Err`, or a typed outcome such as `ClaimLost` or `Rejected`) is logged at DEBUG at most: the caller decides. WARN and ERROR are for what Forge swallows: background retries, fallbacks, `Drop` findings, caught panics, and a secondary failure while a primary one is returned. |
//! | P2 | **ERROR:** a Forge invariant broke or data is at risk, and no caller can be told. |
//! | P3 | **WARN:** degraded but continuing, and **edge-triggered** whenever the cause can repeat (per request, poll, tick or row): the first failure is WARN, repeats are DEBUG, recovery is INFO. |
//! | P4 | **INFO:** a state change an operator wants by default, O(1) per process or per outage. Never a "nothing happened" line (`pending=0`, `deleted=0`), never "starting X" when "X completed" follows, never per request, row, task, poll or tick. |
//! | P5 | **DEBUG:** what was decided and why, with the inputs of the decision; about 3 events per unit of work at most. |
//! | P6 | **TRACE:** per iteration, phase, statement, probe or poll. A hot path logs at TRACE only. |
//! | P7 | **A new event starts at DEBUG.** Promoting it to INFO or WARN takes the O(1) or edge-trigger argument in review. |
//!
//! [`FailureEdge`] tracks the failure run of P3: every Forge crate uses it instead of its own flag.
//!
//! By situation:
//!
//! | Situation | Level |
//! | --- | --- |
//! | Background retry (lease renewal, subscription reconnect, outbox row, heartbeat) | First failure WARN; later attempts DEBUG with `attempt`, `max_attempts`, `delay_ms`; recovery INFO. |
//! | Foreground retry whose final result is returned (`with_transaction_retrying`, `with_transaction_effects_retrying`) | DEBUG per attempt. Connection setup at startup (`operation = "connect"`) stays WARN. |
//! | Retry refused (commit outcome unknown, budget spent, error not retryable) | DEBUG with `reason`. |
//! | Fallback entered (Redis to local, cache to memory) | WARN once at the transition, INFO on recovery, DEBUG or TRACE per use while degraded. |
//! | Row lock wait | A TRACE span. |
//! | Cross-process migration lock | DEBUG on acquire with `waited_ms`; INFO once if the first try failed. |
//! | Skipped work | DEBUG with `reason`; TRACE if it fires on every poll. |
//! | Config resolution (pool options, PRAGMAs, defaults) | DEBUG once, with key names and Forge's own constants, never product configuration values. The backend actually chosen is INFO, one line per pool or cache. |
//! | Invalid configuration value at read time | WARN once per key per reload, not per read. |
//! | Startup and shutdown phases | "phase completed" INFO with `elapsed_ms`; "starting phase" DEBUG. A phase failure is ERROR only in the runner that folds it into a report. |
//! | Per-request paths (middleware, auth, cache, rate limits) | DEBUG for decisions, TRACE for detail, never INFO; WARN only edge-triggered. |
//! | Hot loops (consumer poll, wakeup, transaction phase, health probe) | TRACE only, and no span above TRACE per iteration. |
//! | Caught panic | ERROR with a static message and no payload (`panic_message` is denied). |
//!
//! Field names, units and the values never logged are in [`fields`].
//!
//! # Spans
//!
//! - **S1, level.** A span frames events only while it is enabled itself, so its level is that of
//!   the most severe events that need its context: a span around a migrator whose own lines are
//!   INFO is INFO. A span per unit of work on a hot path, such as a database transaction, is DEBUG
//!   or TRACE: at INFO every unit pays for building it. The level counts the events a span frames
//!   in the default INFO output: a span stays INFO even when WARN or ERROR lines fall inside it,
//!   and a WARN-only filter drops that context on purpose; S2 still holds, so those lines do not
//!   repeat the span's fields to make up for it.
//! - **S2, fields.** Events inside a span do not repeat its fields.
//! - **S3, attaching.** Async code uses [`Instrument::instrument`]; [`Span::enter`] is for
//!   synchronous code only and never held across `.await`. A spawned task gets its span before
//!   `spawn`. A field known later is declared `name = _` and filled with [`record!`]. A disabled
//!   span evaluates no field.
//! - **S4, the `log` output** has no real spans: each record carries its span scope instead, as a
//!   message prefix and `span.field` key-values.
//!
//! # Outputs
//!
//! [`Logging`] installs one level filter and one layer per configured output. The product selects
//! the outputs by cargo feature; Forge crates depend on this crate with `default-features = false`.
//!
//! | Feature | Output |
//! | --- | --- |
//! | `fmt` (default) | text or JSON to stdout or a rotating file, written by a non-blocking worker; what it drops (full queue, refused write) is in [`LoggingGuard::sink_health`] and on stderr |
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
mod escaped_chain;
mod failure_edge;
pub mod fields;
mod filter;
mod init;
mod level;
mod macros;
mod output;
mod sensitive;
mod span;
mod startup_notes;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
#[cfg(any(test, feature = "log", feature = "test-support"))]
mod visit;

pub use config::{
    DEFAULT_RETENTION, LogFormat, LoggingConfig, LoggingConfigError, ModulePathProblem,
    OutputConfig, Retention, Rotation,
};
pub use escaped_chain::EscapedChain;
pub use failure_edge::{FailureEdge, FailureRun, Recovery};
pub use filter::{DirectiveProblem, RustLogError};
pub use init::{Logging, LoggingGuard, LoggingInitError, SinkHealth};
pub use level::{Level, LevelFilter, UnknownLevel};
#[cfg(feature = "log")]
pub use output::log::LogTarget;
pub use sensitive::Sensitive;
pub use span::{Entered, Instrument, Instrumented, Span, WithDispatch};
pub use startup_notes::StartupNotes;
