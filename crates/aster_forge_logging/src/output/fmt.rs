//! The tracing-subscriber fmt output: text or JSON, to stdout or a (rolling) file, written by a
//! non-blocking worker whose guard [`LoggingGuard`](crate::LoggingGuard) keeps.

use std::io::IsTerminal as _;
use std::path::{Path, PathBuf};

use tracing_appender::non_blocking::{NonBlocking, WorkerGuard};
use tracing_appender::rolling;

use super::BoxedLayer;
use crate::config::DEFAULT_RETENTION;
use crate::config::file_names::RotatedName;
use crate::{LogFormat, LoggingConfigError, LoggingInitError, Retention, Rotation};
use cleanup::RetainedAppender;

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
    let Some(name) = RotatedName::new(file_name, rotation) else {
        let appender = rolling::Builder::new()
            .rotation(rolling::Rotation::NEVER)
            .filename_prefix(file_name)
            .build(directory)
            .map_err(|init| error(std::io::Error::other(init)))?;
        let (writer, guard) = tracing_appender::non_blocking(appender);
        return Ok((layer(format, writer, false), guard));
    };
    // `aster.log` rotates to `aster.<date>.log`; a name without an extension gets
    // `<name>.<date>`. tracing-appender's own pruning stays off (no `max_log_files`): it would
    // match neighbouring files, so `cleanup` is the one retention path.
    let builder = rolling::Builder::new()
        .rotation(if rotation == Rotation::Hourly {
            rolling::Rotation::HOURLY
        } else {
            rolling::Rotation::DAILY
        })
        .filename_prefix(name.stem());
    let builder = match name.extension() {
        Some(extension) => builder.filename_suffix(extension),
        None => builder,
    };
    let appender = builder
        .build(directory)
        .map_err(|init| error(std::io::Error::other(init)))?;
    let (writer, guard) = match retention.unwrap_or(DEFAULT_RETENTION) {
        Retention::All => tracing_appender::non_blocking(appender),
        Retention::Files(files) => {
            let keep = usize::try_from(files.get()).unwrap_or(usize::MAX);
            let retained = RetainedAppender::open(appender, directory.to_path_buf(), name, keep)
                .map_err(error)?;
            tracing_appender::non_blocking(retained)
        }
    };
    Ok((layer(format, writer, false), guard))
}

fn layer(format: LogFormat, writer: NonBlocking, ansi: bool) -> BoxedLayer {
    let layer = tracing_subscriber::fmt::layer()
        .with_writer(writer)
        .with_ansi(ansi);
    // Debug builds point at the call site; release builds keep lines short.
    #[cfg(debug_assertions)]
    let layer = layer.with_file(true).with_line_number(true);
    match format {
        LogFormat::Text => Box::new(layer),
        LogFormat::Json => Box::new(layer.json()),
    }
}

mod cleanup;

#[cfg(test)]
pub(crate) mod tests;
