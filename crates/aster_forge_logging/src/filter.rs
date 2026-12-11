//! The one level filter, from `LoggingConfig` or from `RUST_LOG`.
//!
//! Both use `target=level` semantics (`tracing_subscriber::filter::Targets`): a default level and
//! per-target levels, matched by module-path prefix, longest first. There are no span or field
//! directives and no regular expressions, so every output filters the same way.

use std::ffi::OsString;

use tracing_subscriber::filter::Targets;

use crate::config::{ModulePathProblem, check_module_path};
use crate::{LevelFilter, LoggingConfig};

/// `RUST_LOG` is set but is not a `level` / `target=level` list. Logging refuses to start.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RustLogError {
    /// The value is not valid Unicode.
    #[error("RUST_LOG is not valid Unicode")]
    NotUnicode,
    /// A comma-separated directive is neither a level nor `target=level`. The directive itself is
    /// not repeated: the position names it.
    #[error(
        "RUST_LOG directive {position} (1-based, empty directives counted) {problem}; use `level` \
         or `target=level` (a module path and one of off, error, warn, info, debug, trace); span \
         and field directives are not supported"
    )]
    InvalidDirective {
        /// The directive's 1-based position in the comma-separated list.
        position: usize,
        /// What is wrong with it.
        problem: DirectiveProblem,
    },
}

/// Why a `RUST_LOG` directive was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum DirectiveProblem {
    /// The level, bare or after `=`, is not one of off, error, warn, info, debug, trace.
    #[error("has an unknown level")]
    UnknownLevel,
    /// The part before `=` is not a module path.
    #[error("has a target that {0}")]
    Target(ModulePathProblem),
}

/// A resolved filter: the level for unlisted targets (none means off) and per-target levels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Filter {
    default: Option<LevelFilter>,
    targets: Vec<(String, LevelFilter)>,
}

impl Filter {
    pub(crate) fn from_config(config: &LoggingConfig) -> Self {
        Self {
            default: Some(config.level),
            targets: config
                .targets
                .iter()
                .map(|(target, level)| (target.clone(), *level))
                .collect(),
        }
    }

    /// Parses a `RUST_LOG` value. Empty directives are skipped; a list without a bare level
    /// logs only the listed targets.
    pub(crate) fn from_rust_log(value: &str) -> Result<Self, RustLogError> {
        let mut filter = Self {
            default: None,
            targets: Vec::new(),
        };
        for (index, directive) in value.split(',').map(str::trim).enumerate() {
            if directive.is_empty() {
                continue;
            }
            let invalid = |problem| RustLogError::InvalidDirective {
                position: index.saturating_add(1),
                problem,
            };
            let unknown_level = |_| invalid(DirectiveProblem::UnknownLevel);
            match directive.split_once('=') {
                None => filter.default = Some(directive.parse().map_err(unknown_level)?),
                Some((target, level)) => {
                    let (target, level) = (target.trim(), level.trim());
                    check_module_path(target)
                        .map_err(|problem| invalid(DirectiveProblem::Target(problem)))?;
                    let level = level.parse().map_err(unknown_level)?;
                    filter.targets.push((target.to_owned(), level));
                }
            }
        }
        Ok(filter)
    }

    /// Resolves the active filter: `RUST_LOG` when it is set and not blank, else the config.
    /// Returns the `RUST_LOG` value too when it won, for the override notice.
    pub(crate) fn resolve(
        config: &LoggingConfig,
        rust_log: Option<OsString>,
    ) -> Result<(Self, Option<String>), RustLogError> {
        let Some(value) = rust_log else {
            return Ok((Self::from_config(config), None));
        };
        #[expect(
            clippy::map_err_ignore,
            reason = "the error is the variable's value, which never goes into an error (R1)"
        )]
        let value = value.into_string().map_err(|_| RustLogError::NotUnicode)?;
        if value.trim().is_empty() {
            return Ok((Self::from_config(config), None));
        }
        Ok((Self::from_rust_log(&value)?, Some(value)))
    }

    /// The most verbose level any target enables.
    pub(crate) fn max_level(&self) -> LevelFilter {
        self.targets
            .iter()
            .map(|(_, level)| *level)
            .chain(self.default)
            .max()
            .unwrap_or(LevelFilter::Off)
    }

    pub(crate) fn to_targets(&self) -> Targets {
        let targets = Targets::new().with_targets(
            self.targets
                .iter()
                .map(|(target, level)| (target.clone(), level.to_tracing())),
        );
        match self.default {
            Some(level) => targets.with_default(level.to_tracing()),
            None => targets,
        }
    }
}

#[cfg(test)]
mod tests;
