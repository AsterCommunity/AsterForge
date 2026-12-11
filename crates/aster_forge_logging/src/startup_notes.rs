//! What startup work before logging had to tell the operator (#495).

use crate::Level;

/// Notes for the operator from startup work that runs before logging is installed, such as
/// writing generated secrets or migrating `config.toml`: each an operator's line with a level,
/// naming keys and paths, never a value.
///
/// The work that writes the notes hands them out: `aster_forge_config`'s `migrate_config` returns
/// them, `ensure_generated_secrets` takes them and hands them back in its report, and
/// [`Logging::init`](crate::Logging::init) takes them as a required argument (#613). There is no
/// empty constructor for a program that loads its configuration file through those functions:
/// pass on what they return. It emits every note at its level right after the subscriber is
/// installed (target `aster_forge_logging::startup_notes`), so no caller can forget them. A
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
/// # fn load() -> (aster_forge_logging::LoggingConfig, aster_forge_logging::StartupNotes) {
/// #     (Default::default(), aster_forge_logging::StartupNotes::without_config_file())
/// # }
/// // The product's loader returns the notes of its configuration file work with the config.
/// let (logging_config, notes) = load();
/// let _logging = aster_forge_logging::Logging::from_config(&logging_config).init(notes)?;
/// # Ok::<(), aster_forge_logging::LoggingInitError>(())
/// ```
///
/// Notes nobody passes on warn: they are `must_use`.
///
/// ```compile_fail
/// #![deny(unused_must_use)]
/// fn load() -> Result<aster_forge_logging::StartupNotes, ()> {
///     Ok(aster_forge_logging::StartupNotes::without_config_file())
/// }
/// fn start() -> Result<(), ()> {
///     load()?;
///     Ok(())
/// }
/// ```
///
/// Taken, they compile (the twin of the doctest above, so only the dropped notes fail it):
///
/// ```
/// #![deny(unused_must_use)]
/// fn load() -> Result<aster_forge_logging::StartupNotes, ()> {
///     Ok(aster_forge_logging::StartupNotes::without_config_file())
/// }
/// fn start() -> Result<(), ()> {
///     let _notes = load()?;
///     Ok(())
/// }
/// # start().unwrap();
/// ```
#[derive(Debug)]
#[must_use = "pass the notes to Logging::init, or take them"]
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
    /// No notes, for a program that does no configuration file work before logging (no
    /// `aster_forge_config::file` migration or generated secret): an example, a tool. Next to a
    /// loader that runs that work it is a mistake: pass on the loader's notes instead.
    pub const fn without_config_file() -> Self {
        Self { notes: Vec::new() }
    }

    /// The empty collector a configuration file loader starts from. Only `aster_forge_config`'s
    /// file loaders call it (a cross-crate constructor cannot be crate-private); products get
    /// their notes from those loaders.
    #[doc(hidden)]
    pub const fn __from_config_loader() -> Self {
        Self { notes: Vec::new() }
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
                Severity::Info | Severity::Warn => unlogged.push((severity, text)),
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
            #[expect(
                clippy::let_underscore_must_use,
                reason = "a drop must not panic, and stderr is the last place to report to"
            )]
            let _ = writeln!(stderr, "{}: {text}", severity.level());
        }
    }
}

#[cfg(test)]
mod tests;
