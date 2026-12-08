//! Declared migrations of the product's `config.toml`: renamed, reshaped and removed keys.
//!
//! A product that renames or reshapes a configuration key declares the change once, as a
//! [`ConfigMigration`], and [`migrate_config`] applies it to the operator's file at startup,
//! before the configuration is loaded and validated, instead of refusing to start and asking for
//! a manual edit on every instance. The primitives:
//!
//! - [`ConfigMigration::Rename`] moves a key's value (and its comments) to a new key. Both set is
//!   a conflict: startup is refused and the operator keeps one.
//! - [`ConfigMigration::Remove`] deletes a key that no longer means anything, with the reason
//!   logged.
//! - [`ConfigMigration::Transform`] hands one table to a product function
//!   ([`SectionTransform`]) that replaces old keys with their new shape, or refuses a value it
//!   cannot carry over.
//!
//! Migrations apply in the declared order, each to the result of the ones before it, and only
//! where they match: a file that already has the new shape is read and left alone, so the step
//! runs on every start. When something applies, the previous content is first saved to
//! `<file>.bak-<UTC timestamp>` (private, next to the file), then the file is rewritten through
//! [`config_file`]'s write path (comments kept, sidecar lock, atomic and
//! durable replace, links and read-only files refused). Each applied migration is logged with its
//! key paths, never a value.
//!
//! Environment variables are never rewritten: a variable that sets an old key refuses startup with
//! [`ConfigMigrationError::Environment`], which names what replaces it. Whether the environment
//! sets a key is the product's question, answered by its own mapping; [`EnvironmentKeys`] answers
//! it as config-rs's `Environment` source reads the variables. Every refusal names the
//! keys that need a manual edit.
//!
//! A product's declarations are compatibility paths for configurations older releases wrote, so
//! each carries the 1.0 removal marker with its condition (#399); the mechanism itself is not
//! one.

use std::path::{Path, PathBuf};

use toml_edit::{DocumentMut, Entry, Key, TableLike};

use crate::config_file::{self, ConfigFileError, Pauses, Rewrite};

mod environment;
mod logging;

pub use environment::{ENVIRONMENT_SEPARATOR, EnvironmentKeys};
pub use logging::LEGACY_LOGGING_OUTPUTS;

/// One declared change to the configuration file. Key paths are table names then the key:
/// `&["auth", "mfa_secret_key"]` is `mfa_secret_key` in `[auth]`.
pub enum ConfigMigration<'a> {
    /// Moves `from`'s value, with the comments above it, to `to`, creating `to`'s tables where
    /// missing. Refused when both are set.
    Rename {
        /// The old key.
        from: &'a [&'a str],
        /// The new key.
        to: &'a [&'a str],
    },
    /// Deletes `key`, logging `reason`.
    Remove {
        /// The removed key.
        key: &'a [&'a str],
        /// Why it is gone, for the log and for an environment variable that still sets it
        /// ("the reload channel is derived from the namespace").
        reason: &'a str,
    },
    /// Rewrites old keys of one table through a product function.
    Transform(SectionTransform<'a>),
}

impl std::fmt::Debug for ConfigMigration<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Rename { from, to } => formatter
                .debug_struct("Rename")
                .field("from", from)
                .field("to", to)
                .finish(),
            Self::Remove { key, reason } => formatter
                .debug_struct("Remove")
                .field("key", key)
                .field("reason", reason)
                .finish(),
            Self::Transform(transform) => {
                formatter.debug_tuple("Transform").field(transform).finish()
            }
        }
    }
}

/// The function a [`ConfigMigration::Transform`] runs on its table.
pub type TransformFn = dyn Fn(&mut dyn TableLike) -> Result<(), TransformRefusal>;

/// A table rewrite: it applies when `table` holds any of `keys`, and must leave none of them.
pub struct SectionTransform<'a> {
    /// The table's path: `&["logging"]`.
    pub table: &'a [&'a str],
    /// The old keys the transform consumes. Their presence makes it apply, and their environment
    /// variables are refused.
    pub keys: &'a [&'a str],
    /// What replaces them, for the log and the refusals: `"[[logging.outputs]]"`.
    pub replacement: &'a str,
    /// Rewrites the table, standard or inline. It removes every key of `keys` it finds, or
    /// refuses with the key it cannot carry over; a refusal leaves the file unchanged.
    pub transform: &'a TransformFn,
}

impl std::fmt::Debug for SectionTransform<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SectionTransform")
            .field("table", &self.table)
            .field("keys", &self.keys)
            .field("replacement", &self.replacement)
            .finish_non_exhaustive()
    }
}

/// Why a [`SectionTransform`] cannot carry a key over. Name the key and the problem, never the
/// value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransformRefusal {
    key: String,
    reason: String,
}

impl TransformRefusal {
    /// A refusal of `key` (in the transformed table) for `reason` ("must be `text` or `json`").
    #[must_use]
    pub fn new(key: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            reason: reason.into(),
        }
    }

    /// The refused key, relative to the transformed table.
    #[must_use]
    pub fn key(&self) -> &str {
        &self.key
    }

    /// Why it was refused.
    #[must_use]
    pub fn reason(&self) -> &str {
        &self.reason
    }
}

/// A product's migrations and how its environment overrides are named.
#[derive(Debug)]
pub struct ConfigMigrations<'a> {
    /// The prefix of the product's environment overrides, for the canonical variable names in
    /// refusals: with `"ASTER"`, `auth.master_key` is `ASTER__AUTH__MASTER_KEY` (the prefix, then
    /// each path segment in upper case, joined by `__`).
    pub env_prefix: &'a str,
    /// The migrations, in the order they apply.
    pub migrations: &'a [ConfigMigration<'a>],
}

/// What [`migrate_config`] did.
#[derive(Debug, Clone, Default)]
pub struct ConfigMigrationReport {
    applied: Vec<String>,
    backup: Option<PathBuf>,
}

impl ConfigMigrationReport {
    /// The applied migrations, described by key path, such as
    /// `renamed auth.mfa_secret_key to auth.master_key`; empty when the file needed none.
    #[must_use]
    pub fn applied(&self) -> &[String] {
        &self.applied
    }

    /// The backup of the previous content, when the file was rewritten.
    #[must_use]
    pub fn backup(&self) -> Option<&Path> {
        self.backup.as_deref()
    }
}

/// What [`migrate_config_content`] produced: the migrated content, never written.
#[derive(Clone)]
pub struct MigratedContent {
    content: String,
    applied: Vec<String>,
}

impl MigratedContent {
    /// The content with the matching migrations applied (the input when none matched).
    #[must_use]
    pub fn content(&self) -> &str {
        &self.content
    }

    /// The applied migrations, as [`ConfigMigrationReport::applied`] describes them.
    #[must_use]
    pub fn applied(&self) -> &[String] {
        &self.applied
    }
}

impl std::fmt::Debug for MigratedContent {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MigratedContent")
            .field("applied", &self.applied)
            .finish_non_exhaustive()
    }
}

/// Why [`migrate_config`] or [`migrate_config_content`] refused. Never contains values or file
/// content.
#[derive(Debug, thiserror::Error)]
pub enum ConfigMigrationError {
    /// Reading or rewriting the file failed, or it is a link or read-only and a migration
    /// applies.
    #[error(transparent)]
    File(#[from] ConfigFileError),
    /// A renamed key and its new name are both set.
    #[error(
        "{from} was renamed to {to}, and {} sets both: keep the value under {to} and delete {from}",
        path.display()
    )]
    Conflict {
        /// The configuration file.
        path: PathBuf,
        /// The old key, dotted.
        from: String,
        /// The new key, dotted.
        to: String,
    },
    /// A transform cannot carry a key over.
    #[error(
        "{key} in {} cannot be migrated to {replacement} ({reason}); edit it by hand",
        path.display()
    )]
    Refused {
        /// The configuration file.
        path: PathBuf,
        /// The refused key, dotted.
        key: String,
        /// What replaces the transformed keys.
        replacement: String,
        /// Why.
        reason: String,
    },
    /// An environment variable sets an old key. Environment variables are never rewritten.
    #[error(
        "the environment sets {key} ({name}, in any case and with `.` or `__`), which is no longer read: {fix}"
    )]
    Environment {
        /// The old key, dotted.
        key: String,
        /// Its canonical variable name; the product may read other spellings of it.
        name: String,
        /// What to set instead, or why the key is gone.
        fix: String,
    },
    /// A migration is declared wrong (a product bug).
    #[error("configuration migration {migration} is declared wrong: {problem}")]
    Declaration {
        /// The migration, by its keys.
        migration: String,
        /// What is wrong.
        problem: &'static str,
    },
}

/// Applies the migrations of `plan` that match the configuration at `path`.
///
/// Call it at startup before anything else reads or writes the file (in particular before
/// `generated_secrets::ensure_generated_secrets` (feature `generated-secrets`), so a renamed
/// secret is moved, not generated anew), then load the configuration as usual. `env_sets_key`
/// reports whether the environment sets the key at a path (`&["auth", "mfa_secret_key"]`) as the
/// product reads it: a product that loads through config-rs's
/// `Environment::with_prefix(prefix).separator("__")` passes
/// `|path| keys.sets(path)` with `keys` an [`EnvironmentKeys::from_process`], and `|_| false`
/// when it reads no environment. It is a parameter so tests do not touch the process
/// environment. `clock` names the backup. A missing
/// file needs no migration. Blocks while another process holds the configuration's lock.
///
/// # Errors
///
/// Returns a [`ConfigMigrationError`] when an environment variable sets an old key, a renamed key
/// and its new name are both set, a transform refuses a value, a migration is declared wrong, or
/// the file cannot be read, parsed or (when a migration applies) backed up and replaced, including
/// a read-only or linked file. The file is unchanged then, except for
/// [`ConfigFileError::DirectorySync`]: it was replaced, but its durability is unknown.
pub fn migrate_config(
    path: &Path,
    plan: &ConfigMigrations<'_>,
    env_sets_key: impl Fn(&[&str]) -> bool,
    clock: &dyn aster_forge_utils::time::Clock,
) -> Result<ConfigMigrationReport, ConfigMigrationError> {
    check_declarations(plan)?;
    refuse_environment(plan, &env_sets_key)?;
    let rewritten =
        config_file::rewrite(path, &Migrations(plan), Some(clock), &mut Pauses::default())?;
    let applied = rewritten.applied.unwrap_or_default();
    for change in &applied {
        aster_forge_logging::info!(
            change = %change,
            config_file = %path.display(),
            "migrated the configuration"
        );
    }
    if let Some(backup) = &rewritten.backup {
        aster_forge_logging::info!(
            backup = %backup.display(),
            config_file = %path.display(),
            "saved the configuration as it was before the migration"
        );
    }
    Ok(ConfigMigrationReport {
        applied,
        backup: rewritten.backup,
    })
}

/// Applies the migrations of `plan` to `content`, the configuration read from `path` (named in
/// errors), without writing anything: for a load that must not change the file, such as a
/// read-only CLI check, so it reads an old file as the next start will migrate it. The same
/// refusals as [`migrate_config`] apply, except that nothing is backed up or replaced.
///
/// # Errors
///
/// Returns a [`ConfigMigrationError`] when an environment variable sets an old key, a renamed key
/// and its new name are both set, a transform refuses a value, a migration is declared wrong, or
/// `content` is not valid TOML.
pub fn migrate_config_content(
    path: &Path,
    content: &str,
    plan: &ConfigMigrations<'_>,
    env_sets_key: impl Fn(&[&str]) -> bool,
) -> Result<MigratedContent, ConfigMigrationError> {
    check_declarations(plan)?;
    refuse_environment(plan, &env_sets_key)?;
    let mut document = config_file::parse(path, content)?;
    let applied = Migrations(plan).apply(&mut document, path)?;
    let content = if applied.is_empty() {
        content.to_owned()
    } else {
        document.to_string()
    };
    Ok(MigratedContent { content, applied })
}

/// The declared migrations as one [`Rewrite`].
struct Migrations<'p, 'a>(&'p ConfigMigrations<'a>);

impl Rewrite for Migrations<'_, '_> {
    type Error = ConfigMigrationError;
    type Applied = Vec<String>;

    /// Runs the migrations on a copy: they apply only where they match, so a copy that comes out
    /// unchanged needs no write. A conflict or a refusal is reported here already, on the
    /// lock-free read.
    fn needed(&self, document: &DocumentMut, file: &Path) -> Result<bool, ConfigMigrationError> {
        let mut copy = document.clone();
        Ok(!self.apply(&mut copy, file)?.is_empty())
    }

    fn apply(
        &self,
        document: &mut DocumentMut,
        file: &Path,
    ) -> Result<Vec<String>, ConfigMigrationError> {
        let mut applied = Vec::new();
        for migration in self.0.migrations {
            let change = match migration {
                ConfigMigration::Rename { from, to } => rename(document, from, to, file)?,
                ConfigMigration::Remove { key, reason } => remove(document, key, reason, file)?,
                ConfigMigration::Transform(transform) => {
                    apply_transform(document, transform, file)?
                }
            };
            applied.extend(change);
        }
        Ok(applied)
    }
}

fn rename(
    document: &mut DocumentMut,
    from: &[&str],
    to: &[&str],
    file: &Path,
) -> Result<Option<String>, ConfigMigrationError> {
    let (Some((from_key, from_table)), Some((to_key, to_table))) =
        (from.split_last(), to.split_last())
    else {
        return Ok(None);
    };
    let Some(decor) = config_file::table(document, from_table, file)?
        .and_then(|table| table.get_key_value(from_key))
        .map(|(key, _)| key.leaf_decor().clone())
    else {
        return Ok(None);
    };
    if config_file::table(document, to_table, file)?.is_some_and(|table| table.contains_key(to_key))
    {
        return Err(ConfigMigrationError::Conflict {
            path: file.to_path_buf(),
            from: config_file::dotted(from),
            to: config_file::dotted(to),
        });
    }
    let Some(item) = config_file::existing_table_mut(document, from_table, file)?
        .and_then(|table| table.remove(from_key))
    else {
        return Ok(None);
    };
    let mut new_key = Key::new(*to_key);
    *new_key.leaf_decor_mut() = decor;
    match config_file::table_mut(document, to_table, file)?.entry_format(&new_key) {
        Entry::Vacant(entry) => {
            entry.insert(item);
        }
        // Checked above, on the same document.
        Entry::Occupied(_) => {
            return Err(ConfigMigrationError::Conflict {
                path: file.to_path_buf(),
                from: config_file::dotted(from),
                to: config_file::dotted(to),
            });
        }
    }
    Ok(Some(format!(
        "renamed {} to {}",
        config_file::dotted(from),
        config_file::dotted(to)
    )))
}

fn remove(
    document: &mut DocumentMut,
    key: &[&str],
    reason: &str,
    file: &Path,
) -> Result<Option<String>, ConfigMigrationError> {
    let Some((name, table)) = key.split_last() else {
        return Ok(None);
    };
    let removed = config_file::existing_table_mut(document, table, file)?
        .and_then(|table| table.remove(name))
        .is_some();
    Ok(removed.then(|| format!("removed {} ({reason})", config_file::dotted(key))))
}

fn apply_transform(
    document: &mut DocumentMut,
    transform: &SectionTransform<'_>,
    file: &Path,
) -> Result<Option<String>, ConfigMigrationError> {
    let Some(table) = config_file::existing_table_mut(document, transform.table, file)? else {
        return Ok(None);
    };
    let present = transform
        .keys
        .iter()
        .filter(|key| table.contains_key(key))
        .map(|key| key_path(transform.table, key))
        .collect::<Vec<_>>();
    if present.is_empty() {
        return Ok(None);
    }
    (transform.transform)(table).map_err(|refusal| ConfigMigrationError::Refused {
        path: file.to_path_buf(),
        key: key_path(transform.table, refusal.key()),
        replacement: transform.replacement.to_owned(),
        reason: refusal.reason,
    })?;
    if transform.keys.iter().any(|key| table.contains_key(key)) {
        return Err(ConfigMigrationError::Declaration {
            migration: transform_name(transform),
            problem: "the transform left one of its keys in place",
        });
    }
    Ok(Some(format!(
        "replaced {} with {}",
        present.join(", "),
        transform.replacement
    )))
}

/// Refuses migrations a product declared wrong, before anything is read.
fn check_declarations(plan: &ConfigMigrations<'_>) -> Result<(), ConfigMigrationError> {
    let declaration =
        |migration: String, problem| Err(ConfigMigrationError::Declaration { migration, problem });
    if plan.env_prefix.is_empty() {
        return declaration("env_prefix".to_owned(), "the environment prefix is empty");
    }
    for migration in plan.migrations {
        match migration {
            ConfigMigration::Rename { from, to } => {
                let name = format!(
                    "rename {} -> {}",
                    config_file::dotted(from),
                    config_file::dotted(to)
                );
                if from.is_empty() || to.is_empty() {
                    return declaration(name, "a key path is empty");
                }
                if from == to {
                    return declaration(name, "the old and the new key are the same");
                }
            }
            ConfigMigration::Remove { key: [], .. } => {
                return declaration("remove".to_owned(), "the key path is empty");
            }
            ConfigMigration::Transform(transform) if transform.keys.is_empty() => {
                return declaration(transform_name(transform), "it names no keys");
            }
            ConfigMigration::Remove { .. } | ConfigMigration::Transform(_) => {}
        }
    }
    Ok(())
}

/// Refuses an environment variable that sets an old key: environment variables are never
/// rewritten.
fn refuse_environment(
    plan: &ConfigMigrations<'_>,
    env_sets_key: &impl Fn(&[&str]) -> bool,
) -> Result<(), ConfigMigrationError> {
    let refused = |path: &[&str], fix: String| {
        Err(ConfigMigrationError::Environment {
            key: config_file::dotted(path),
            name: env_name(plan.env_prefix, path),
            fix,
        })
    };
    for migration in plan.migrations {
        match migration {
            ConfigMigration::Rename { from, to } if env_sets_key(from) => {
                return refused(
                    from,
                    format!(
                        "it was renamed to {}; set {} instead",
                        config_file::dotted(to),
                        env_name(plan.env_prefix, to)
                    ),
                );
            }
            ConfigMigration::Remove { key, reason } if env_sets_key(key) => {
                return refused(key, format!("it was removed ({reason}); unset it"));
            }
            ConfigMigration::Transform(transform) => {
                for key in transform.keys {
                    let mut path = transform.table.to_vec();
                    path.push(key);
                    if env_sets_key(&path) {
                        return refused(
                            &path,
                            format!(
                                "it was replaced by {}; configure that instead",
                                transform.replacement
                            ),
                        );
                    }
                }
            }
            ConfigMigration::Rename { .. } | ConfigMigration::Remove { .. } => {}
        }
    }
    Ok(())
}

/// `<prefix>__<SEGMENT>__<SEGMENT>`, the canonical variable of a key.
fn env_name(prefix: &str, path: &[&str]) -> String {
    let mut name = prefix.to_owned();
    for segment in path {
        name.push_str(ENVIRONMENT_SEPARATOR);
        name.push_str(&segment.to_ascii_uppercase());
    }
    name
}

fn key_path(table: &[&str], key: &str) -> String {
    let mut path = table.to_vec();
    path.push(key);
    config_file::dotted(&path)
}

fn transform_name(transform: &SectionTransform<'_>) -> String {
    format!(
        "transform {} -> {}",
        config_file::dotted(transform.table),
        transform.replacement
    )
}

#[cfg(test)]
mod tests;
