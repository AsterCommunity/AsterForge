//! The tracing-subscriber fmt output: text or JSON, to stdout or a (rotating) file, written by a
//! non-blocking worker whose guard [`LoggingGuard`](crate::LoggingGuard) keeps.

use std::io::IsTerminal as _;
use std::path::{Path, PathBuf};

use tracing_appender::non_blocking::{NonBlocking, WorkerGuard};

use super::BoxedLayer;
use crate::config::DEFAULT_RETENTION;
use crate::output::fmt::file_names::RotatedName;
use crate::{LogFormat, LoggingConfigError, LoggingInitError, Retention, Rotation};
use rotating::RotatingFile;

/// Standard output. Text is coloured only when stdout is a terminal.
pub(crate) fn console(format: LogFormat) -> (BoxedLayer, WorkerGuard) {
    let ansi = format == LogFormat::Text && std::io::stdout().is_terminal();
    let (writer, guard) = tracing_appender::non_blocking(std::io::stdout());
    (layer(format, writer, ansi), guard)
}

/// A file, created with its directory, rotated when `rotation` says so.
pub(crate) fn file(
    path: &Path,
    format: LogFormat,
    rotation: Rotation,
    retention: Option<Retention>,
) -> Result<(BoxedLayer, WorkerGuard), LoggingInitError> {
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
    let (writer, guard) = match RotatedName::new(file_name, rotation) {
        None => tracing_appender::non_blocking(
            rotating::open_append(&directory.join(file_name)).map_err(error)?,
        ),
        // `aster.log` rotates to `aster.<date>.log`; a name without an extension gets
        // `<name>.<date>`. `cleanup` is the one retention path.
        Some(name) => {
            let keep = match retention.unwrap_or(DEFAULT_RETENTION) {
                Retention::All => None,
                Retention::Files(files) => Some(usize::try_from(files.get()).unwrap_or(usize::MAX)),
            };
            tracing_appender::non_blocking(
                RotatingFile::open(directory.to_path_buf(), name, keep).map_err(error)?,
            )
        }
    };
    Ok((layer(format, writer, false), guard))
}

fn layer(format: LogFormat, writer: NonBlocking, ansi: bool) -> BoxedLayer {
    let layer = tracing_subscriber::fmt::layer()
        .with_writer(writer)
        .with_ansi(ansi);
    // Debug builds point at the call site; release builds keep lines short.
    let location = cfg!(debug_assertions);
    match format {
        LogFormat::Text => Box::new(layer.with_file(location).with_line_number(location)),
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
mod rotating;

#[cfg(test)]
pub(crate) mod tests;
