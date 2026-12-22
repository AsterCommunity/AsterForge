//! The builder that installs logging once per process.

use std::path::PathBuf;

use tracing_subscriber::Registry;
use tracing_subscriber::layer::SubscriberExt as _;

use crate::filter::{Filter, RustLogError};
use crate::output::BoxedLayer;
#[cfg(feature = "log")]
use crate::output::log::{LogForward, LogTarget, Sink};
use crate::{LevelFilter, LoggingConfig, LoggingConfigError, OutputConfig, StartupNotes};

/// Installs logging from a [`LoggingConfig`]: one level filter, one layer per output, and the
/// bridge that brings `log`-only crates onto the same events, except with a `log` output given
/// `LogTarget::Installed`, where those crates write straight to the product's logger.
///
/// ```no_run
/// let config = aster_forge_logging::LoggingConfig::default();
/// // The notes of the startup work that ran before logging (generated secrets, migrations), as
/// // the product's loader returned them; a program without that work has none.
/// let notes = aster_forge_logging::StartupNotes::without_config_file();
/// let _logging = aster_forge_logging::Logging::from_config(&config).init(notes)?;
/// // Keep `_logging` alive until shutdown: dropping it flushes and stops the writers.
/// # Ok::<(), aster_forge_logging::LoggingInitError>(())
/// ```
///
/// Everything that would leave the process logging differently from what was configured refuses
/// to start ([`LoggingInitError`]): an invalid section, an invalid `RUST_LOG`, a file that cannot
/// be opened, and a global subscriber or `log` logger installed by someone else. A valid
/// `RUST_LOG` replaces `level` and `targets`, and logging says so once at INFO after start.
#[must_use = "nothing is installed until `init` is called"]
pub struct Logging<'config> {
    config: &'config LoggingConfig,
    #[cfg(feature = "log")]
    log_target: Option<LogTarget>,
}

/// Keeps the outputs running: the non-blocking writers stop and the `log` target is flushed when
/// this drops. Hold it until the process exits.
#[must_use = "dropping the guard stops the log writers"]
pub struct LoggingGuard {
    #[cfg(feature = "fmt")]
    // Held for their Drop, which flushes and stops the writers; the counters live there too.
    writers: Vec<crate::output::fmt::sink::Output>,
    #[cfg(feature = "log")]
    log_sink: Option<Sink>,
}

/// What the non-blocking `fmt` outputs dropped since [`Logging::init`], with no line of it
/// landing anywhere: lines a full queue refused, and writes or flushes an output refused (a full
/// disk, a closed pipe). Both are cumulative and saturating, summed over the configured console
/// and file outputs, and both report on stderr at their edge (each first failure of a run, and
/// the first write after it recovers, for a refused write; the first drop ever observed, for a
/// full queue), because the worker cannot log through the subscriber it serves. Zero is healthy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SinkHealth {
    /// Lines the non-blocking queue refused because it was full (128,000 buffered by default):
    /// the line was dropped.
    pub dropped_lines: u64,
    /// Writes and flushes the output refused (the failing line, or the batch's flush, was
    /// dropped). Upstream's worker swallows the error; the wrapper around it counts it.
    pub write_errors: u64,
}

impl std::fmt::Debug for LoggingGuard {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LoggingGuard")
            .finish_non_exhaustive()
    }
}

impl LoggingGuard {
    /// The cumulative counters of the non-blocking `fmt` outputs since `init`, summed over every
    /// configured console and file output: lines a full queue dropped, and writes or flushes an
    /// output refused. Zero for a build without `fmt` and for a healthy process. The stderr
    /// reports when one of them starts are the edge; this is the running total to read or expose
    /// from a health check.
    #[must_use]
    pub fn sink_health(&self) -> SinkHealth {
        #[cfg(feature = "fmt")]
        {
            self.writers
                .iter()
                .fold(SinkHealth::default(), |total, output| {
                    let health = output.health();
                    SinkHealth {
                        dropped_lines: total.dropped_lines.saturating_add(health.dropped_lines),
                        write_errors: total.write_errors.saturating_add(health.write_errors),
                    }
                })
        }
        #[cfg(not(feature = "fmt"))]
        {
            SinkHealth::default()
        }
    }
}

impl Drop for LoggingGuard {
    fn drop(&mut self) {
        #[cfg(feature = "log")]
        if let Some(sink) = &self.log_sink {
            sink.flush();
        }
    }
}

/// Logging could not start. Each variant is a startup failure: the service should not run.
#[derive(Debug, thiserror::Error)]
pub enum LoggingInitError {
    /// The `[logging]` section breaks a rule.
    #[error(transparent)]
    Config(#[from] LoggingConfigError),
    /// `RUST_LOG` is set but invalid.
    #[error(transparent)]
    RustLog(#[from] RustLogError),
    /// A file output cannot be created or opened. A section has at most one file output, so the
    /// text needs no path; the `path` field and the source say which and why.
    #[error("cannot open the log file")]
    File {
        /// The configured path.
        path: PathBuf,
        /// Why.
        #[source]
        source: std::io::Error,
    },
    /// A global `tracing` subscriber is already installed.
    #[error(
        "a global tracing subscriber is already installed; initialize aster_forge_logging once, \
         before anything else installs one"
    )]
    SubscriberInstalled,
    /// A global `log` logger is already installed, so `log`-only crates cannot be bridged.
    #[error(
        "a global `log` logger is already installed, so log-only crates cannot be bridged; \
         initialize aster_forge_logging first, or, to log through that logger, configure a `log` \
         output with `LogTarget::Installed`"
    )]
    LogLoggerInstalled,
    /// `LogTarget::Installed` was given, but no global `log` logger is installed.
    #[cfg(feature = "log")]
    #[error(
        "`LogTarget::Installed` needs the product's `log` logger installed first (`fast_log::init`, \
         `log::set_logger`), but none is"
    )]
    LogLoggerMissing,
    /// The section has a `log` output but [`Logging::log_target`] was not called.
    #[cfg(feature = "log")]
    #[error(
        "logging.outputs has a `log` output, but no `LogTarget` was given to Logging::log_target"
    )]
    LogTargetMissing,
    /// [`Logging::log_target`] was called but the section has no `log` output.
    #[cfg(feature = "log")]
    #[error("a `LogTarget` was given, but logging.outputs has no `log` output to send to it")]
    LogTargetUnused,
}

impl<'config> Logging<'config> {
    /// Starts from `config`; [`init`](Self::init) validates it.
    pub fn from_config(config: &'config LoggingConfig) -> Self {
        Self {
            config,
            #[cfg(feature = "log")]
            log_target: None,
        }
    }

    /// Where the `log` output sends records; required exactly when the section has a `log`
    /// output.
    #[cfg(feature = "log")]
    pub fn log_target(mut self, target: LogTarget) -> Self {
        self.log_target = Some(target);
        self
    }

    /// Validates the section, resolves the filter, opens every output and installs them as the
    /// process's global subscriber, then emits `notes`, the startup notes from before logging,
    /// each at its level; a note the filter drops is printed to stderr instead ([`StartupNotes`]).
    ///
    /// # Errors
    /// Returns a [`LoggingInitError`] and installs no subscriber when the section is invalid,
    /// `RUST_LOG` is invalid, an output cannot be opened, or a global subscriber or `log` logger
    /// is already installed. `notes` are then printed to stderr ([`StartupNotes`]). A global
    /// subscriber is checked before the irreversible `log` bridge is installed, so a retry
    /// after [`LoggingInitError::SubscriberInstalled`] is not blocked by a leftover bridge; only
    /// a subscriber installed concurrently between the check and the installation can leave one
    /// installed alongside the returned error.
    pub fn init(self, notes: StartupNotes) -> Result<LoggingGuard, LoggingInitError> {
        self.init_with_rust_log(std::env::var_os("RUST_LOG"), notes)
    }

    fn init_with_rust_log(
        self,
        rust_log: Option<std::ffi::OsString>,
        notes: StartupNotes,
    ) -> Result<LoggingGuard, LoggingInitError> {
        self.config.validate()?;
        let (filter, rust_log) = Filter::resolve(self.config, rust_log)?;

        let mut outputs = Outputs {
            layers: Vec::with_capacity(self.config.outputs.len()),
            guard: LoggingGuard {
                #[cfg(feature = "fmt")]
                writers: Vec::new(),
                #[cfg(feature = "log")]
                log_sink: None,
            },
            #[cfg(feature = "log")]
            log_target: self.log_target,
        };
        for output in &self.config.outputs {
            outputs.add(output)?;
        }
        #[cfg(feature = "log")]
        if outputs.log_target.is_some() {
            return Err(LoggingInitError::LogTargetUnused);
        }
        let Outputs { layers, guard, .. } = outputs;

        check_no_global_subscriber()?;
        install_log_bridge(&guard, filter.max_level())?;
        let subscriber = Registry::default().with(filter.to_targets()).with(layers);
        #[expect(
            clippy::map_err_ignore,
            reason = "`SetGlobalDefaultError` says only that a subscriber is installed already, \
                      which the variant says"
        )]
        tracing::subscriber::set_global_default(subscriber)
            .map_err(|_| LoggingInitError::SubscriberInstalled)?;
        if let Some(rust_log) = rust_log {
            crate::info!(
                rust_log = %rust_log,
                "RUST_LOG replaces logging.level and logging.targets"
            );
        }
        notes.emit();
        Ok(guard)
    }
}

/// The layers and writer guards built so far, one per configured output.
struct Outputs {
    layers: Vec<BoxedLayer>,
    guard: LoggingGuard,
    #[cfg(feature = "log")]
    log_target: Option<LogTarget>,
}

impl Outputs {
    /// Builds `output`. Validation refused every output this build did not compile; the
    /// fallback arm repeats that refusal rather than skipping one.
    #[cfg_attr(
        not(any(feature = "fmt", feature = "log")),
        expect(clippy::unused_self, reason = "every output arm is compiled out")
    )]
    fn add(&mut self, output: &OutputConfig) -> Result<(), LoggingInitError> {
        match output {
            #[cfg(feature = "fmt")]
            OutputConfig::Console { format } => {
                let (layer, writer) = crate::output::fmt::console(*format);
                self.layers.push(layer);
                self.guard.writers.push(writer);
                Ok(())
            }
            #[cfg(feature = "fmt")]
            OutputConfig::File {
                path,
                format,
                rotation,
                retention,
            } => {
                let (layer, writer) =
                    crate::output::fmt::file(path, *format, *rotation, *retention)?;
                self.layers.push(layer);
                self.guard.writers.push(writer);
                Ok(())
            }
            #[cfg(feature = "log")]
            OutputConfig::Log {} => {
                let target = self
                    .log_target
                    .take()
                    .ok_or(LoggingInitError::LogTargetMissing)?;
                let sink = Sink::new(target);
                self.layers.push(Box::new(LogForward::new(sink.clone())));
                self.guard.log_sink = Some(sink);
                Ok(())
            }
            #[cfg(not(all(feature = "fmt", feature = "log")))]
            output => Err(LoggingConfigError::OutputNotCompiled {
                output: output.kind(),
                feature: output.feature(),
            }
            .into()),
        }
    }
}

/// Refuses an installed global subscriber before [`install_log_bridge`] touches process-wide
/// `log` state: `LogTracer::init` cannot be undone, so without this check a subscriber installed
/// by someone else leaves the bridge installed on failure and blocks every retry with
/// [`LoggingInitError::LogLoggerInstalled`]. Only the global subscriber counts: a scoped
/// `with_default` subscriber on the calling thread is not installed globally and does not refuse
/// initialization.
fn check_no_global_subscriber() -> Result<(), LoggingInitError> {
    // `get_default` prefers the calling thread's scoped dispatcher (`with_default`), which is
    // not a global subscriber. Ask from a fresh thread that has no thread-local dispatcher: its
    // `get_default` is the global view.
    let installed = || {
        tracing::dispatcher::get_default(|dispatch| {
            !dispatch.is::<tracing::subscriber::NoSubscriber>()
        })
    };
    let is_installed = std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name("forge-logging-subscriber-check".to_owned())
            .spawn_scoped(scope, installed)
            .map_or_else(|_| installed(), |handle| handle.join().unwrap_or(true))
    });
    if is_installed {
        Err(LoggingInitError::SubscriberInstalled)
    } else {
        Ok(())
    }
}

/// Installs `tracing-log` as the global `log` logger, so `log`-only crates reach the same
/// filter and outputs; with [`LogTarget::Installed`], checks the product's logger is there
/// instead. Runs after [`check_no_global_subscriber`] and before the subscriber is installed,
/// so a refused or failed bridge leaves no subscriber behind.
fn install_log_bridge(
    #[cfg_attr(
        not(feature = "log"),
        expect(unused_variables, reason = "only the `log` output reads the guard")
    )]
    guard: &LoggingGuard,
    max_level: LevelFilter,
) -> Result<(), LoggingInitError> {
    #[cfg(feature = "log")]
    if matches!(guard.log_sink, Some(Sink::Installed)) {
        // The product's logger receives `log` records directly; logging only checks it is there.
        // Installing the bridge succeeds only when no logger was installed.
        return match tracing_log::LogTracer::builder()
            .with_max_level(LevelFilter::Off.to_log())
            .init()
        {
            Ok(()) => Err(LoggingInitError::LogLoggerMissing),
            Err(_) => Ok(()),
        };
    }
    #[expect(
        clippy::map_err_ignore,
        reason = "`SetLoggerError` says only that a logger is installed already, which the variant \
                  says"
    )]
    tracing_log::LogTracer::builder()
        .with_max_level(max_level.to_log())
        .init()
        .map_err(|_| LoggingInitError::LogLoggerInstalled)?;
    Ok(())
}

#[cfg(test)]
mod tests;
