//! What startup work before logging had to tell the operator (#495).

use crate::Level;

/// Notes for the operator from startup work that runs before logging is installed, such as
/// writing generated secrets or migrating `config.toml`: each an operator's line with a level,
/// naming keys and paths, never a value.
///
/// Pass one collector through that work, then to [`Logging::init`](crate::Logging::init), which
/// takes it as a required argument and emits every note at its level right after the subscriber
/// is installed (target `aster_forge_logging::startup_notes`), so no caller can forget them. A
/// note that does not reach the log is printed to stderr when the collector is dropped, one per
/// line as `<level>: <text>`: after a refused initialization, in a command that never starts
/// logging, and for a note the configured filter would drop (an INFO note under
/// `level = "warn"`), since these notes were never meant to be optional. A product that reports
/// them itself (a CLI's JSON output) or a test takes them with [`take`](Self::take).
///
/// Dropping is the fallback, so a path that skips destructors loses the notes it still holds:
/// `std::process::exit` and a `panic = "abort"` profile. Hand the collector to `init`, or take
/// it, before such a path.

///
/// ```no_run
/// let mut notes = aster_forge_logging::StartupNotes::new();
/// notes.warn("config.toml holds secrets, but its mode gives other users access");
/// let config = aster_forge_logging::LoggingConfig::default();
/// let _logging = aster_forge_logging::Logging::from_config(&config).init(notes)?;
/// # Ok::<(), aster_forge_logging::LoggingInitError>(())
/// ```
#[derive(Debug, Default)]
pub struct StartupNotes {
    notes: Vec<(Severity, String)>,
}

/// The levels a note can have.
#[derive(Debug, Clone, Copy)]
enum Severity {
    Info,
    Warn,
}

impl Severity {
    const fn level(self) -> Level {
        match self {
            Self::Info => Level::Info,
            Self::Warn => Level::Warn,
        }
    }
}

impl StartupNotes {
    /// An empty collector.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a note emitted at INFO: something the operator should know, such as a file that was
    /// created.
    pub fn info(&mut self, text: impl Into<String>) {
        self.notes.push((Severity::Info, text.into()));
    }

    /// Adds a note emitted at WARN: something the operator should act on, while startup goes on.
    pub fn warn(&mut self, text: impl Into<String>) {
        self.notes.push((Severity::Warn, text.into()));
    }

    /// Takes the notes out, in the order they were added, with their levels: for a product that
    /// reports them itself, or a test. Taken notes are neither emitted nor printed.
    #[must_use = "taken notes are reported nowhere else"]
    pub fn take(&mut self) -> Vec<(Level, String)> {
        std::mem::take(&mut self.notes)
            .into_iter()
            .map(|(severity, text)| (severity.level(), text))
            .collect()
    }

    /// Emits every note the installed subscriber records, at its level; the others stay, for
    /// stderr on drop.
    pub(crate) fn emit(mut self) {
        let mut unlogged = Vec::new();
        for (severity, text) in std::mem::take(&mut self.notes) {
            match severity {
                Severity::Info if crate::enabled!(INFO) => {
                    crate::info!(note = %text, "noted before logging started");
                }
                Severity::Warn if crate::enabled!(WARN) => {
                    crate::warn!(note = %text, "noted before logging started");
                }
                _ => unlogged.push((severity, text)),
            }
        }
        self.notes = unlogged;
    }
}

impl Drop for StartupNotes {
    /// Prints what is left to stderr. A failed write is ignored: a drop must not panic, which
    /// during unwinding would abort the process.
    fn drop(&mut self) {
        use std::io::Write as _;
        if self.notes.is_empty() {
            return;
        }
        let mut stderr = std::io::stderr().lock();
        for (severity, text) in &self.notes {
            let _ = writeln!(stderr, "{}: {text}", severity.level());
        }
    }
}

#[cfg(test)]
mod tests;
