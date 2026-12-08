//! What startup work before logging had to tell the operator (#495).

use crate::Level;

/// Notes for the operator from startup work that runs before logging is installed, such as
/// writing generated secrets or migrating `config.toml`: each an operator's line with a level,
/// naming keys and paths, never a value.
///
/// Pass one collector through that work, then to [`Logging::init`](crate::Logging::init), which
/// takes it as a required argument and emits every note at its level right after the subscriber
/// is installed, so no caller can forget them. Notes that never reach logging (a refused
/// initialization, or a command that never starts logging) are printed to stderr when the
/// collector is dropped, one per line, as `<level>: <text>`.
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

    /// The notes so far, in the order they were added, with their levels.
    pub fn entries(&self) -> impl Iterator<Item = (Level, &str)> {
        self.notes
            .iter()
            .map(|(severity, text)| (severity.level(), text.as_str()))
    }

    /// Emits every note through the installed subscriber, at its level.
    pub(crate) fn emit(mut self) {
        for (severity, text) in std::mem::take(&mut self.notes) {
            match severity {
                Severity::Info => crate::info!(note = %text, "noted before logging started"),
                Severity::Warn => crate::warn!(note = %text, "noted before logging started"),
            }
        }
    }
}

impl Drop for StartupNotes {
    #[expect(
        clippy::print_stderr,
        reason = "notes that never reached logging must not be lost, and there is no subscriber"
    )]
    fn drop(&mut self) {
        for (severity, text) in &self.notes {
            eprintln!("{}: {text}", severity.level());
        }
    }
}

#[cfg(test)]
mod tests;
