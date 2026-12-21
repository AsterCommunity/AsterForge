//! The tracing-subscriber fmt output: text or JSON, to stdout or a (rotating) file, written by a
//! non-blocking worker whose guard [`LoggingGuard`](crate::LoggingGuard) keeps. What the worker
//! drops (a full queue, a refused write) is counted in [`crate::SinkHealth`] and reported on
//! stderr at the edge; [`sink`] wraps the queue and the writer.

use std::io::IsTerminal as _;
use std::path::{Path, PathBuf};

use tracing_appender::non_blocking::DEFAULT_BUFFERED_LINES_LIMIT;

use super::BoxedLayer;
use crate::config::DEFAULT_RETENTION;
use crate::output::fmt::file_names::RotatedName;
use crate::{LogFormat, LoggingConfigError, LoggingInitError, Retention, Rotation};
use rotating::RotatingFile;
use sink::{Output, Queue, Target};

/// Standard output. Text is coloured only when stdout is a terminal.
pub(crate) fn console(format: LogFormat) -> (BoxedLayer, Output) {
    let colour = if format == LogFormat::Text && std::io::stdout().is_terminal() {
        Colour::Ansi
    } else {
        Colour::Plain
    };
    let (writer, output) = sink::spawn(
        std::io::stdout(),
        Target::Stdout,
        DEFAULT_BUFFERED_LINES_LIMIT,
    );
    (layer(format, writer, colour), output)
}

/// A file, created with its directory, rotated when `rotation` says so.
pub(crate) fn file(
    path: &Path,
    format: LogFormat,
    rotation: Rotation,
    retention: Option<Retention>,
) -> Result<(BoxedLayer, Output), LoggingInitError> {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| LoggingConfigError::FilePath {
            path: path.to_path_buf(),
        })?;
    let directory = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let error = |source: std::io::Error| LoggingInitError::File {
        path: PathBuf::from(path),
        source,
    };
    let target = Target::File(path.to_path_buf());
    let (writer, output) = match RotatedName::new(file_name, rotation) {
        None => sink::spawn(
            rotating::open_append(&directory.join(file_name)).map_err(error)?,
            target,
            DEFAULT_BUFFERED_LINES_LIMIT,
        ),
        // `aster.log` rotates to `aster.<date>.log`; a name without an extension gets
        // `<name>.<date>`. `cleanup` is the one retention path.
        Some(name) => {
            let keep = match retention.unwrap_or(DEFAULT_RETENTION) {
                Retention::All => None,
                Retention::Files(files) => Some(usize::try_from(files.get()).unwrap_or(usize::MAX)),
            };
            sink::spawn(
                RotatingFile::open(directory.to_path_buf(), name, keep).map_err(error)?,
                target,
                DEFAULT_BUFFERED_LINES_LIMIT,
            )
        }
    };
    Ok((layer(format, writer, Colour::Plain), output))
}

/// Whether text output is coloured with ANSI escapes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Colour {
    Ansi,
    Plain,
}

fn layer(format: LogFormat, writer: Queue, colour: Colour) -> BoxedLayer {
    let layer = tracing_subscriber::fmt::layer()
        .with_writer(writer)
        .with_ansi(colour == Colour::Ansi);
    // Debug builds point at the call site; release builds keep lines short.
    let location = if cfg!(debug_assertions) {
        SourceLocation::Written
    } else {
        SourceLocation::Omitted
    };
    let written = location == SourceLocation::Written;
    match format {
        LogFormat::Text => Box::new(layer.with_file(written).with_line_number(written)),
        LogFormat::Json => Box::new(
            layer
                .fmt_fields(tracing_subscriber::fmt::format::JsonFields::new())
                .event_format(json::JsonLines::new(location)),
        ),
    }
}

mod cleanup;
mod file_names;
pub(crate) mod json;
pub(crate) mod sink;

/// Whether an event names the file and line it was emitted from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SourceLocation {
    Written,
    Omitted,
}
mod rotating;

#[cfg(test)]
pub(crate) mod tests;
