//! `LoggingConfig`, the `[logging]` section a product embeds, and its rules.

use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};

use crate::LevelFilter;

mod retention;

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
    /// A `targets` key that is not a module path. The key itself is not repeated: the position
    /// names it.
    #[error(
        "logging.targets key {position} (1-based, in sorted key order) {problem}; use \
         `crate_name` or `crate_name::module`"
    )]
    InvalidTarget {
        /// The key's 1-based position among the `targets` keys, sorted as Rust sorts strings.
        position: usize,
        /// Why it is not a module path.
        problem: ModulePathProblem,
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
    /// A second output of one kind: two consoles or two `log` outputs would duplicate every line,
    /// and a service writes one log file.
    #[error("logging.outputs has more than one `{output}` output")]
    DuplicateOutput {
        /// The output's `kind`.
        output: &'static str,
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
    /// Checks the rules serde cannot: at least one output and at most one of each kind (console,
    /// file, log), each compiled in, a file path ending in a file name, retention only with
    /// rotation, and module-path targets.
    ///
    /// # Errors
    /// Returns the first rule broken.
    pub fn validate(&self) -> Result<(), LoggingConfigError> {
        if self.outputs.is_empty() {
            return Err(LoggingConfigError::NoOutputs);
        }
        for (index, target) in self.targets.keys().enumerate() {
            check_module_path(target).map_err(|problem| LoggingConfigError::InvalidTarget {
                position: index.saturating_add(1),
                problem,
            })?;
        }
        let mut seen_kinds: Vec<&'static str> = Vec::new();
        for output in &self.outputs {
            if !output.is_compiled() {
                return Err(LoggingConfigError::OutputNotCompiled {
                    output: output.kind(),
                    feature: output.feature(),
                });
            }
            if seen_kinds.contains(&output.kind()) {
                return Err(LoggingConfigError::DuplicateOutput {
                    output: output.kind(),
                });
            }
            seen_kinds.push(output.kind());
            if let OutputConfig::File {
                path,
                rotation,
                retention,
                ..
            } = output
            {
                if !names_a_file(path) {
                    return Err(LoggingConfigError::FilePath { path: path.clone() });
                }
                if *rotation == Rotation::Never && retention.is_some() {
                    return Err(LoggingConfigError::RetentionWithoutRotation {
                        path: path.clone(),
                    });
                }
            }
        }
        Ok(())
    }
}

/// Whether `path` ends in a UTF-8 file name, not in `..`, a separator or `.`.
fn names_a_file(path: &Path) -> bool {
    let ends_in_separator = path
        .as_os_str()
        .as_encoded_bytes()
        .last()
        .is_some_and(|byte| std::path::is_separator(char::from(*byte)));
    !ends_in_separator
        && path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| !name.ends_with('.'))
}

/// Why a `targets` key or a `RUST_LOG` target is not a module path: `segment(::segment)*`, each
/// segment ASCII letters, digits and `_`, not starting with a digit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ModulePathProblem {
    /// It is empty, or a `::` has nothing on one side.
    #[error("has an empty segment")]
    EmptySegment,
    /// A segment starts with a digit.
    #[error("has a segment starting with a digit")]
    LeadingDigit,
    /// A character other than ASCII letters, digits, `_` and the `::` separator.
    #[error("contains a character other than ASCII letters, digits, `_` and `::`")]
    InvalidCharacter,
}

/// Checks that `target` is `segment(::segment)*`, each segment ASCII letters, digits and `_`, not
/// starting with a digit.
pub(crate) fn check_module_path(target: &str) -> Result<(), ModulePathProblem> {
    for segment in target.split("::") {
        let mut bytes = segment.bytes();
        match bytes.next() {
            None => return Err(ModulePathProblem::EmptySegment),
            Some(first) if first.is_ascii_digit() => return Err(ModulePathProblem::LeadingDigit),
            Some(_) => {}
        }
        if !segment
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        {
            return Err(ModulePathProblem::InvalidCharacter);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
