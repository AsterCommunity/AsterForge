//! `LoggingConfig`, the `[logging]` section a product embeds, and its rules.

use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};

use crate::LevelFilter;

pub(crate) mod file_names;
mod retention;

use file_names::{WrittenNames, lexically_normal, may_be_same_directory};
pub use retention::Retention;

/// What a rotating file output keeps when it states no retention: the newest 5 files.
pub const DEFAULT_RETENTION: Retention = Retention::Files(NonZeroU32::MIN.saturating_add(4));

/// The `[logging]` section: one level filter and the outputs every event goes to.
///
/// ```toml
/// [logging]
/// level = "info"
/// targets = { aster_forge_db = "debug", "sea_orm_migration::migrator" = "warn" }
///
/// [[logging.outputs]]
/// kind = "console"
/// format = "text"
///
/// [[logging.outputs]]
/// kind = "file"
/// path = "logs/aster.log"
/// format = "json"
/// rotation = "daily"
/// retention = 7
/// ```
///
/// Unknown keys are refused, so a section written for the earlier shape (`format`, `file`,
/// `enable_rotation`, `max_backups` at the top level) fails at load instead of being ignored.
/// [`validate`](Self::validate) holds the remaining rules; `aster_forge_config`'s `logging`
/// feature runs it at load.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct LoggingConfig {
    /// The level for every target not listed in [`targets`](Self::targets). Default `info`.
    pub level: LevelFilter,
    /// Per-target levels, keyed by module path (`aster_forge_db`, `sqlx::query`). A target
    /// matches itself and every module below it; the longest match wins.
    pub targets: BTreeMap<String, LevelFilter>,
    /// Where events go. Default: one text console output.
    pub outputs: Vec<OutputConfig>,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            level: LevelFilter::default(),
            targets: BTreeMap::new(),
            outputs: vec![OutputConfig::Console {
                format: LogFormat::default(),
            }],
        }
    }
}

/// One output. Each needs its cargo feature on `aster_forge_logging`, which the product selects.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum OutputConfig {
    /// Standard output (feature `fmt`). Text uses colours only when stdout is a terminal.
    Console {
        /// Line format.
        #[serde(default)]
        format: LogFormat,
    },
    /// A file, optionally rotated (feature `fmt`). Its directory is created when missing.
    File {
        /// The file path. With rotation, the date goes between the stem and the extension:
        /// `logs/aster.log` becomes `logs/aster.2026-12-06.log`.
        path: PathBuf,
        /// Line format.
        #[serde(default)]
        format: LogFormat,
        /// When to start a new file. Default `daily`.
        #[serde(default)]
        rotation: Rotation,
        /// Rotated files kept. Only with rotation; default [`DEFAULT_RETENTION`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retention: Option<Retention>,
    },
    /// Forwards to a `log::Log` implementation such as `fast_log` (feature `log`), given to
    /// [`Logging::log_target`](crate::Logging) in code. It takes no other key; a struct variant,
    /// so a stray key (`format`) is refused like everywhere else in the section.
    Log {},
}

impl OutputConfig {
    /// The `kind` this output is configured with.
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Console { .. } => "console",
            Self::File { .. } => "file",
            Self::Log {} => "log",
        }
    }

    /// The `aster_forge_logging` feature that builds this output.
    #[must_use]
    pub const fn feature(&self) -> &'static str {
        match self {
            Self::Console { .. } | Self::File { .. } => "fmt",
            Self::Log {} => "log",
        }
    }

    /// Whether this build compiled the output in.
    #[must_use]
    pub const fn is_compiled(&self) -> bool {
        match self {
            Self::Console { .. } | Self::File { .. } => cfg!(feature = "fmt"),
            Self::Log {} => cfg!(feature = "log"),
        }
    }
}

/// The line format of a console or file output.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, serde::Deserialize, serde::Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum LogFormat {
    /// Human-readable lines.
    #[default]
    Text,
    /// One JSON object per line, never coloured.
    Json,
}

/// When a file output starts a new file.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, serde::Deserialize, serde::Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum Rotation {
    /// One file, appended to.
    Never,
    /// A new file every hour.
    Hourly,
    /// A new file every day.
    #[default]
    Daily,
}

/// A `[logging]` section that breaks a rule. Each message names the key to fix.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LoggingConfigError {
    /// `outputs` is empty, so nothing would be logged.
    #[error("logging.outputs is empty; configure at least one output (console, file or log)")]
    NoOutputs,
    /// A `targets` key that is not a module path.
    #[error(
        "logging.targets key `{target}` is not a module path; use `crate_name` or \
         `crate_name::module` (ASCII letters, digits and `_`, segments joined by `::`)"
    )]
    Target {
        /// The key as written.
        target: String,
    },
    /// An output whose cargo feature this build does not compile.
    #[error(
        "logging output `{output}` is not compiled in; enable the `{feature}` feature of \
         aster_forge_logging in the product"
    )]
    OutputNotCompiled {
        /// The output's `kind`.
        output: &'static str,
        /// The feature to enable.
        feature: &'static str,
    },
    /// A second console or log output, which would duplicate every line.
    #[error("logging.outputs has more than one `{output}` output")]
    DuplicateOutput {
        /// The output's `kind`.
        output: &'static str,
    },
    /// Two file outputs writing the same file. Paths are compared after dropping `.` and
    /// resolving `..` lexically, so `a.log` and `./a.log` are the same file.
    #[error(
        "logging.outputs has two file outputs writing the same file, `{}` and `{}`",
        first.display(),
        second.display()
    )]
    DuplicateFile {
        /// The first output's path, as written.
        first: PathBuf,
        /// The second output's path, as written.
        second: PathBuf,
    },
    /// A file path that does not end in a UTF-8 file name (empty, `..`, or a directory with a
    /// trailing separator) or whose file name ends in `.`, which rotation cannot split into a
    /// stem and an extension and some filesystems strip.
    #[error(
        "logging file output path `{}` must end in a UTF-8 file name that does not end in `.`",
        path.display()
    )]
    FilePath {
        /// The path as written.
        path: PathBuf,
    },
    /// A rotating file output whose retention would delete another file output's files: both
    /// write to the same directory, or to directories validation cannot tell apart without the
    /// working directory (an absolute and a relative path, or relative paths climbing a
    /// different number of `..`), and the other's file names match the `<stem>.<date>.<ext>`
    /// pattern the retention cleanup deletes by.
    #[error(
        "logging file output `{}` deletes old rotated files named like its own, and that \
         pattern matches the files of output `{}`, which writes to the same directory or may \
         (paths are compared as written, without the working directory); give one of them a \
         different file name, write both directories the same way, or set retention = \"all\" \
         on `{}`",
        path.display(),
        other.display(),
        path.display()
    )]
    RetentionDeletesOtherOutput {
        /// The output whose retention cleanup would delete, as written.
        path: PathBuf,
        /// The output whose files it would delete, as written.
        other: PathBuf,
    },
    /// `retention` on a file output with `rotation = "never"`, where nothing rotates.
    #[error(
        "logging file output `{}` sets retention without rotation; remove retention or set \
         rotation to hourly or daily",
        path.display()
    )]
    RetentionWithoutRotation {
        /// The output's path.
        path: PathBuf,
    },
}

impl LoggingConfig {
    /// Checks the rules serde cannot: at least one output, each compiled in and not duplicated,
    /// file paths ending in a file name, retention only with rotation, no retention cleanup that
    /// would delete another file output's files, and module-path targets.
    ///
    /// # Errors
    /// Returns the first rule broken.
    pub fn validate(&self) -> Result<(), LoggingConfigError> {
        if self.outputs.is_empty() {
            return Err(LoggingConfigError::NoOutputs);
        }
        if let Some(target) = self.targets.keys().find(|target| !is_module_path(target)) {
            return Err(LoggingConfigError::Target {
                target: target.clone(),
            });
        }
        let mut seen_kinds: Vec<&'static str> = Vec::new();
        let mut files: Vec<FileOutput<'_>> = Vec::new();
        for output in &self.outputs {
            if !output.is_compiled() {
                return Err(LoggingConfigError::OutputNotCompiled {
                    output: output.kind(),
                    feature: output.feature(),
                });
            }
            match output {
                OutputConfig::Console { .. } | OutputConfig::Log {} => {
                    if seen_kinds.contains(&output.kind()) {
                        return Err(LoggingConfigError::DuplicateOutput {
                            output: output.kind(),
                        });
                    }
                    seen_kinds.push(output.kind());
                }
                OutputConfig::File {
                    path,
                    rotation,
                    retention,
                    ..
                } => {
                    let Some(file_name) = file_name(path) else {
                        return Err(LoggingConfigError::FilePath { path: path.clone() });
                    };
                    let normal = lexically_normal(path);
                    if let Some(first) = files.iter().find(|file| file.normal == normal) {
                        return Err(LoggingConfigError::DuplicateFile {
                            first: first.path.to_path_buf(),
                            second: path.clone(),
                        });
                    }
                    if *rotation == Rotation::Never && retention.is_some() {
                        return Err(LoggingConfigError::RetentionWithoutRotation {
                            path: path.clone(),
                        });
                    }
                    let prunes =
                        matches!(retention.unwrap_or(DEFAULT_RETENTION), Retention::Files(_));
                    files.push(FileOutput {
                        path,
                        directory: normal.parent().map(Path::to_path_buf).unwrap_or_default(),
                        normal,
                        names: WrittenNames::new(file_name, *rotation),
                        prunes,
                    });
                }
            }
        }
        refuse_retention_overlap(&files)
    }
}

/// A file output as validation compares it with the others.
struct FileOutput<'config> {
    /// The path as written.
    path: &'config Path,
    /// The path, lexically normal.
    normal: PathBuf,
    /// The normal path's directory; empty for a bare file name.
    directory: PathBuf,
    names: WrittenNames<'config>,
    /// Whether a retention cleanup deletes this output's old rotated files.
    prunes: bool,
}

/// Refuses an output whose retention cleanup would delete another output's files in the same
/// directory, or in one that may be the same (see [`may_be_same_directory`]).
fn refuse_retention_overlap(files: &[FileOutput<'_>]) -> Result<(), LoggingConfigError> {
    for (index, pruning) in files.iter().enumerate() {
        let WrittenNames::Rotated(pattern) = &pruning.names else {
            continue;
        };
        if !pruning.prunes {
            continue;
        }
        let victim = files.iter().enumerate().find(|(other_index, other)| {
            *other_index != index
                && may_be_same_directory(&other.directory, &pruning.directory)
                && pattern.matches_files_of(&other.names)
        });
        if let Some((_, other)) = victim {
            return Err(LoggingConfigError::RetentionDeletesOtherOutput {
                path: pruning.path.to_path_buf(),
                other: other.path.to_path_buf(),
            });
        }
    }
    Ok(())
}

/// The UTF-8 file name `path` ends in, when it does not end in `..`, a separator or `.`.
fn file_name(path: &Path) -> Option<&str> {
    let ends_in_separator = path
        .as_os_str()
        .as_encoded_bytes()
        .last()
        .is_some_and(|byte| std::path::is_separator(char::from(*byte)));
    if ends_in_separator {
        return None;
    }
    path.file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.ends_with('.'))
}

/// Whether `target` is `segment(::segment)*`, each segment ASCII letters, digits and `_`, not
/// starting with a digit.
pub(crate) fn is_module_path(target: &str) -> bool {
    target.split("::").all(|segment| {
        let mut bytes = segment.bytes();
        bytes
            .next()
            .is_some_and(|first| first.is_ascii_alphabetic() || first == b'_')
            && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    })
}

#[cfg(test)]
mod tests;
