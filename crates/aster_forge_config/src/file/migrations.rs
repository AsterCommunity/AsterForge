//! Declared migrations of the product's `config.toml`: renamed, reshaped and removed keys.
//!
//! A product that renames or reshapes a configuration key declares the change once, as a
//! [`ConfigMigration`], and [`migrate_config`] applies it to the operator's file at startup,
//! before the configuration is loaded and validated, instead of refusing to start and asking for
//! a manual edit on every instance. The primitives:
//!
//! - [`ConfigMigration::Rename`] moves a key's value (and its comments) to a new key. Both set is
//!   a conflict: startup is refused and the operator keeps one.
//! - [`ConfigMigration::Remove`] deletes a key that no longer means anything; the operator's note
//!   gives the reason.
//! - [`ConfigMigration::Transform`] hands one table to a product function
//!   ([`SectionTransform`]) that replaces old keys with their new shape, or refuses a value it
//!   cannot carry over.
//!
//! Migrations apply in the declared order, each to the result of the ones before it, and only
//! where they match: a file that already has the new shape is read and left alone, so the step
//! runs on every start. When something applies, the previous content is first saved to
//! `<file>.bak-<UTC timestamp>` (private, next to the file; `-N` is appended when a backup with
//! that name already exists), then the file is rewritten through
//! [`write`](mod@write)'s write path (comments kept, sidecar lock, atomic and
//! durable replace, links and read-only files refused).
//!
//! [`migrate_config`] runs before the configuration is loaded, so before logging is set up from
//! it, and it logs nothing: what it did goes into the [`StartupNotes`] it returns, each applied
//! migration by key path (never a value) and the backup's path, which
//! `aster_forge_logging::Logging::init` takes and emits. A
//! load that must not change the file (a read-only CLI check) uses [`migrate_config_read_only`],
//! which reads the file and migrates its content in memory.
//!
//! Environment variables are never rewritten: a variable that sets an old key refuses startup with
//! [`ConfigMigrationError::Environment`], which names what replaces it. Whether the environment
//! sets a key is the product's question, answered by its own mapping; [`EnvironmentKeys`](crate::file::environment::EnvironmentKeys) answers
//! it as config-rs's `Environment` source reads the variables. Every refusal names the
//! keys that need a manual edit.
//!
//! A product's declarations are compatibility paths for configurations older releases wrote, so
//! each carries the 1.0 removal marker with its condition (#399); the mechanism itself is not
//! one.

use std::path::{Path, PathBuf};

use aster_forge_logging::StartupNotes;
use toml_edit::{DocumentMut, Entry, Key, TableLike};

use crate::file::write::{self, ConfigFileError, NoHooks, Rewrite};

mod logging;

pub use logging::LEGACY_LOGGING_OUTPUTS;

use crate::file::environment::ENVIRONMENT_SEPARATOR;

/// One declared change to the configuration file. Key paths are table names then the key:
/// `&["auth", "mfa_secret_key"]` is `mfa_secret_key` in `[auth]`. Declarations are `'static`
/// (a product's `const` list), so a refusal names their keys without copying text.
pub enum ConfigMigration {
    /// Moves `from`'s value, with the comments above it, to `to`, creating `to`'s tables where
    /// missing. Refused when both are set.
    Rename {
        /// The old key.
        from: &'static [&'static str],
        /// The new key.
        to: &'static [&'static str],
    },
    /// Deletes `key`, logging `reason`.
    Remove {
        /// The removed key.
        key: &'static [&'static str],
        /// Why it is gone, for the log and for an environment variable that still sets it
        /// ("the reload channel is derived from the namespace").
        reason: &'static str,
    },
    /// Rewrites old keys of one table through a product function.
    Transform(SectionTransform),
}

impl std::fmt::Debug for ConfigMigration {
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

/// The function a [`ConfigMigration::Transform`] runs on its table: a function pointer, as a
/// declaration is a constant that captures nothing (#613).
pub type TransformFn = fn(&mut dyn TableLike) -> Result<(), TransformRefusal>;

/// A table rewrite: it applies when `table` holds any of `keys`, and must leave none of them.
pub struct SectionTransform {
    /// The table's path: `&["logging"]`.
    pub table: &'static [&'static str],
    /// The old keys the transform consumes. Their presence makes it apply, and their environment
    /// variables are refused.
    pub keys: &'static [&'static str],
    /// What replaces them, for the log and the refusals: `"[[logging.outputs]]"`.
    pub replacement: &'static str,
    /// Rewrites the table, standard or inline. It removes every key of `keys` it finds, or
    /// refuses with the key it cannot carry over; a refusal leaves the file unchanged.
    pub transform: TransformFn,
}

impl std::fmt::Debug for SectionTransform {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SectionTransform")
            .field("table", &self.table)
            .field("keys", &self.keys)
            .field("replacement", &self.replacement)
            .finish_non_exhaustive()
    }
}

/// Why a [`SectionTransform`] cannot carry a key over: the key and the problem, never the value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransformRefusal {
    key: &'static str,
    reason: &'static str,
}

impl TransformRefusal {
    /// A refusal of `key` (in the transformed table) for `reason` ("must be `text` or `json`").
    #[must_use]
    pub const fn new(key: &'static str, reason: &'static str) -> Self {
        Self { key, reason }
    }

    /// The refused key, relative to the transformed table.
    #[must_use]
    pub const fn key(&self) -> &'static str {
        self.key
    }

    /// Why it was refused.
    #[must_use]
    pub const fn reason(&self) -> &'static str {
        self.reason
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
    pub migrations: &'a [ConfigMigration],
}

/// A key a migration names: the tables on its path, then the key. Displays dotted
/// (`auth.mfa_secret_key`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConfigKeyPath {
    table: &'static [&'static str],
    key: &'static str,
}

impl ConfigKeyPath {
    /// The key at `path` (tables, then the key); `None` for an empty path.
    #[must_use]
    pub fn of(path: &'static [&'static str]) -> Option<Self> {
        path.split_last().map(|(key, table)| Self { table, key })
    }

    /// The tables on the path, outermost first.
    #[must_use]
    pub const fn table(&self) -> &'static [&'static str] {
        self.table
    }

    /// The key in its table.
    #[must_use]
    pub const fn key(&self) -> &'static str {
        self.key
    }

    /// The path's segments, the key last.
    fn segments(&self) -> Vec<&'static str> {
        let mut segments = self.table.to_vec();
        segments.push(self.key);
        segments
    }

    /// `<prefix>__<SEGMENT>__<SEGMENT>`, the canonical variable of the key.
    fn variable(&self, prefix: &str) -> String {
        let mut name = prefix.to_owned();
        for segment in self.segments() {
            name.push_str(ENVIRONMENT_SEPARATOR);
            name.push_str(&segment.to_ascii_uppercase());
        }
        name
    }
}

impl std::fmt::Display for ConfigKeyPath {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for segment in self.table {
            write!(formatter, "{segment}.")?;
        }
        formatter.write_str(self.key)
    }
}

/// What an operator does about an environment variable [`ConfigMigrationError::Environment`]
/// refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnvironmentFix {
    /// The key was renamed: set the new one's variable.
    Renamed {
        /// The new key.
        to: ConfigKeyPath,
        /// Its canonical variable.
        name: String,
    },
    /// The key was removed: unset the variable.
    Removed {
        /// Why, as the migration declares it.
        reason: &'static str,
    },
    /// The key was replaced by another shape: configure that.
    Replaced {
        /// What replaces it (`[[logging.outputs]]`).
        replacement: &'static str,
    },
}

impl std::fmt::Display for EnvironmentFix {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Renamed { to, name } => {
                write!(formatter, "it was renamed to {to}; set {name} instead")
            }
            Self::Removed { reason } => write!(formatter, "it was removed ({reason}); unset it"),
            Self::Replaced { replacement } => {
                write!(
                    formatter,
                    "it was replaced by {replacement}; configure that instead"
                )
            }
        }
    }
}

/// What a run of the migrations did, which [`migrate_config`] turns into notes.
#[derive(Debug)]
struct Migrated {
    applied: Vec<String>,
    backup: Option<PathBuf>,
    unsynced_directory: Option<std::io::ErrorKind>,
}

/// Why [`migrate_config`] or [`migrate_config_read_only`] refused. Never contains values or file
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
        /// The old key.
        from: ConfigKeyPath,
        /// The new key.
        to: ConfigKeyPath,
    },
    /// A transform cannot carry a key over.
    #[error(
        "{key} in {} cannot be migrated to {replacement} ({reason}); edit it by hand",
        path.display()
    )]
    Refused {
        /// The configuration file.
        path: PathBuf,
        /// The refused key.
        key: ConfigKeyPath,
        /// What replaces the transformed keys.
        replacement: &'static str,
        /// Why, as the transform states it.
        reason: &'static str,
    },
    /// An environment variable sets an old key. Environment variables are never rewritten.
    #[error(
        "the environment sets {key} ({name}, in any case and with `.` or `__`), which is no longer read: {fix}"
    )]
    Environment {
        /// The old key.
        key: ConfigKeyPath,
        /// Its canonical variable name; the product may read other spellings of it.
        name: String,
        /// What to do instead.
        fix: EnvironmentFix,
    },
    /// The migration at `index` of the list is declared wrong (a product bug).
    #[error("the configuration migration at index {index} is declared wrong: {problem}")]
    Declaration {
        /// Its position in [`ConfigMigrations::migrations`], from 0.
        index: usize,
        /// What is wrong.
        problem: DeclarationProblem,
    },
    /// [`ConfigMigrations::env_prefix`] is empty (a product bug).
    #[error("the configuration migrations have an empty environment prefix")]
    EmptyEnvironmentPrefix,
}

/// What is wrong with a declared migration ([`ConfigMigrationError::Declaration`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum DeclarationProblem {
    /// A rename's or a removal's key path is empty.
    #[error("a key path is empty")]
    EmptyKeyPath,
    /// A rename's old and new key are the same.
    #[error("the old and the new key are the same")]
    SameKey,
    /// A transform names no keys.
    #[error("the transform names no keys")]
    NoKeys,
    /// A transform left one of its keys in the table.
    #[error("the transform left one of its keys in place")]
    TransformLeftKey,
}

/// Applies the migrations of `plan` that match the configuration at `path`.
///
/// Call it at startup before anything else reads or writes the file (in particular before
/// `generated_secrets::ensure_generated_secrets` (feature `generated-secrets`), so a renamed
/// secret is moved, not generated anew), then load the configuration as usual. `env_sets_key`
/// reports whether the environment sets the key at a path (`&["auth", "mfa_secret_key"]`) as the
/// product reads it: a product that loads through config-rs's
/// `Environment::with_prefix(prefix).separator("__")` passes
/// `|path| keys.sets(path)` with `keys` an [`EnvironmentKeys::from_process`](crate::file::environment::EnvironmentKeys::from_process), and `|_| false`
/// when it reads no environment. It is a parameter so tests do not touch the process
/// environment. `clock` names the backup. A missing
/// file needs no migration. Blocks while another process holds the configuration's lock.
///
/// It logs nothing (logging is not set up yet). It returns the startup notes for the operator: at
/// INFO, each applied migration (by key path, never a value) and the backup; at WARN, a failed
/// directory sync before using a file another start wrote. Pass them on, to
/// `generated_secrets::ensure_generated_secrets` when it runs next and then to
/// `aster_forge_logging::Logging::init` (#613): they are the only way a product gets notes.
///
/// # Errors
///
/// Returns a [`ConfigMigrationError`] when an environment variable sets an old key, a renamed key
/// and its new name are both set, a transform refuses a value, a migration is declared wrong, or
/// the file cannot be read, parsed or (when a migration applies) backed up and replaced, including
/// a read-only or linked file, or a filesystem that ignores file modes
/// ([`ConfigFileError::NotPrivate`]). The file is unchanged then, except for
/// [`ConfigFileError::DirectorySync`]: it was replaced, but its durability is unknown.
pub fn migrate_config(
    path: &Path,
    plan: &ConfigMigrations<'_>,
    env_sets_key: impl Fn(&[&str]) -> bool,
    clock: &dyn aster_forge_utils::time::TimeSource,
) -> Result<StartupNotes, ConfigMigrationError> {
    let migrated = run_migrations(path, plan, env_sets_key, clock)?;
    let mut notes = StartupNotes::__from_config_loader();
    let file = path.display();
    for change in &migrated.applied {
        notes.info(format!("migrated {file}: {change}"));
    }
    if let Some(backup) = &migrated.backup {
        notes.info(format!("saved the previous {file} as {}", backup.display()));
    }
    if let Some(kind) = migrated.unsynced_directory {
        notes.warn(write::unsynced_directory_notice(path, kind));
    }
    Ok(notes)
}

fn run_migrations(
    path: &Path,
    plan: &ConfigMigrations<'_>,
    env_sets_key: impl Fn(&[&str]) -> bool,
    clock: &dyn aster_forge_utils::time::TimeSource,
) -> Result<Migrated, ConfigMigrationError> {
    check_declarations(plan)?;
    refuse_environment(plan, &env_sets_key)?;
    let rewritten = write::rewrite(path, &Migrations(plan), Some(clock), &mut NoHooks)?;
    Ok(Migrated {
        applied: rewritten.applied.unwrap_or_default(),
        backup: rewritten.backup,
        unsynced_directory: rewritten.unsynced_directory,
    })
}

/// Reads the configuration at `path` and applies the migrations of `plan` to its content in
/// memory, without writing, locking or backing up anything: for a load that must not change the
/// file, such as a read-only CLI check, so it reads an old file as the next start will migrate
/// it. `None` when there is no file at `path`; the product decides whether that is an error. The
/// same refusals as [`migrate_config`] apply, and the file is read the same way, so a read-only
/// mount or a linked file is fine. Each migration the next start will apply is a note at INFO in
/// the returned [`ReadOnlyConfig`].
///
/// ```no_run
/// use aster_forge_config::file::migrations::{ConfigMigrations, migrate_config_read_only};
/// use aster_forge_config::file::environment::EnvironmentKeys;
///
/// # fn load(path: &std::path::Path, plan: &ConfigMigrations<'_>) -> Result<(), Box<dyn std::error::Error>> {
/// let keys = EnvironmentKeys::from_process(plan.env_prefix);
/// let read = migrate_config_read_only(path, plan, |key| keys.sets(key))?;
/// // `None`: no file; load from the environment only, or refuse with the product's error.
/// let content = read.content;
/// // A command that starts logging passes `read.notes` to `Logging::init`.
/// # drop(read.notes);
/// // Load `content` (config-rs: `File::from_str(&content, FileFormat::Toml)`).
/// # Ok(())
/// # }
/// ```
///
/// # Errors
///
/// Returns a [`ConfigMigrationError`] when an environment variable sets an old key, a renamed key
/// and its new name are both set, a transform refuses a value, a migration is declared wrong, or
/// the file cannot be read ([`ConfigFileError::Io`], or [`ConfigFileError::NotARegularFile`] for
/// a directory) or is not valid TOML.
pub fn migrate_config_read_only(
    path: &Path,
    plan: &ConfigMigrations<'_>,
    env_sets_key: impl Fn(&[&str]) -> bool,
) -> Result<ReadOnlyConfig, ConfigMigrationError> {
    check_declarations(plan)?;
    refuse_environment(plan, &env_sets_key)?;
    let mut notes = StartupNotes::__from_config_loader();
    let Some(write::ConfigFile { content, .. }) = write::read_config(path)? else {
        return Ok(ReadOnlyConfig {
            content: None,
            notes,
        });
    };
    let mut document = write::parse(path, &content)?;
    let applied = Migrations(plan).run(&mut document, path)?;
    if applied.is_empty() {
        return Ok(ReadOnlyConfig {
            content: Some(content),
            notes,
        });
    }
    let file = path.display();
    for change in &applied {
        notes.info(format!(
            "{file} has a key the next start migrates: {change}"
        ));
    }
    Ok(ReadOnlyConfig {
        content: Some(document.to_string()),
        notes,
    })
}

/// What [`migrate_config_read_only`] read: the content as the next start will migrate it (`None`
/// when there is no file; the product decides whether that is an error), and the notes for the
/// operator. Pass the notes on to `aster_forge_logging::Logging::init`, or take them for a
/// command that reports them itself (#613).
#[must_use = "load the content, and pass the notes to Logging::init or take them"]
pub struct ReadOnlyConfig {
    /// The migrated content, `None` without a file.
    pub content: Option<String>,
    /// The migrations the next start applies, at INFO.
    pub notes: StartupNotes,
}

/// The content can hold secrets: `Debug` shows only whether there is one.
impl std::fmt::Debug for ReadOnlyConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ReadOnlyConfig")
            .field("content", &self.content.as_ref().map(|_| "<redacted>"))
            .field("notes", &self.notes)
            .finish()
    }
}

/// The declared migrations as one [`Rewrite`].
struct Migrations<'p, 'a>(&'p ConfigMigrations<'a>);

impl Migrations<'_, '_> {
    fn run(
        &self,
        document: &mut DocumentMut,
        file: &Path,
    ) -> Result<Vec<String>, ConfigMigrationError> {
        let mut applied = Vec::new();
        for (index, migration) in self.0.migrations.iter().enumerate() {
            let change = match migration {
                ConfigMigration::Rename { from, to } => rename(document, from, to, file)?,
                ConfigMigration::Remove { key, reason } => remove(document, key, reason, file)?,
                ConfigMigration::Transform(transform) => {
                    apply_transform(document, index, transform, file)?
                }
            };
            applied.extend(change);
        }
        Ok(applied)
    }
}

impl Rewrite for Migrations<'_, '_> {
    type Error = ConfigMigrationError;
    type Applied = Vec<String>;

    /// Runs the migrations on a copy: they apply only where they match, so a copy that comes out
    /// unchanged needs no write. A conflict or a refusal is reported here already, on the
    /// lock-free read. A missing file needs no migration.
    fn needed(
        &self,
        document: Option<&DocumentMut>,
        file: &Path,
    ) -> Result<bool, ConfigMigrationError> {
        let Some(document) = document else {
            return Ok(false);
        };
        Ok(!self.run(&mut document.clone(), file)?.is_empty())
    }

    fn apply(
        &self,
        document: Option<DocumentMut>,
        file: &Path,
    ) -> Result<(DocumentMut, Vec<String>), ConfigMigrationError> {
        let mut document = document.unwrap_or_default();
        let applied = self.run(&mut document, file)?;
        Ok((document, applied))
    }
}

fn rename(
    document: &mut DocumentMut,
    from: &'static [&'static str],
    to: &'static [&'static str],
    file: &Path,
) -> Result<Option<String>, ConfigMigrationError> {
    let (Some(from), Some(to)) = (ConfigKeyPath::of(from), ConfigKeyPath::of(to)) else {
        return Ok(None);
    };
    let Some(decor) = write::table(document, from.table, file)?
        .and_then(|table| table.get_key_value(from.key))
        .map(|(key, _)| key.leaf_decor().clone())
    else {
        return Ok(None);
    };
    let conflict = || ConfigMigrationError::Conflict {
        path: file.to_path_buf(),
        from,
        to,
    };
    if write::table(document, to.table, file)?.is_some_and(|table| table.contains_key(to.key)) {
        return Err(conflict());
    }
    let Some(item) = write::existing_table_mut(document, from.table, file)?
        .and_then(|table| table.remove(from.key))
    else {
        return Ok(None);
    };
    let mut new_key = Key::new(to.key);
    *new_key.leaf_decor_mut() = decor;
    match write::table_mut(document, to.table, file)?.entry_format(&new_key) {
        Entry::Vacant(entry) => {
            entry.insert(item);
        }
        // Checked above, on the same document.
        Entry::Occupied(_) => return Err(conflict()),
    }
    Ok(Some(format!("renamed {from} to {to}")))
}

fn remove(
    document: &mut DocumentMut,
    key: &'static [&'static str],
    reason: &str,
    file: &Path,
) -> Result<Option<String>, ConfigMigrationError> {
    let Some(key) = ConfigKeyPath::of(key) else {
        return Ok(None);
    };
    let removed = write::existing_table_mut(document, key.table, file)?
        .and_then(|table| table.remove(key.key))
        .is_some();
    Ok(removed.then(|| format!("removed {key} ({reason})")))
}

fn apply_transform(
    document: &mut DocumentMut,
    index: usize,
    transform: &SectionTransform,
    file: &Path,
) -> Result<Option<String>, ConfigMigrationError> {
    let Some(table) = write::existing_table_mut(document, transform.table, file)? else {
        return Ok(None);
    };
    let present = transform
        .keys
        .iter()
        .filter(|key| table.contains_key(key))
        .map(|key| in_table(transform.table, key).to_string())
        .collect::<Vec<_>>();
    if present.is_empty() {
        return Ok(None);
    }
    (transform.transform)(table).map_err(|refusal| ConfigMigrationError::Refused {
        path: file.to_path_buf(),
        key: in_table(transform.table, refusal.key),
        replacement: transform.replacement,
        reason: refusal.reason,
    })?;
    if transform.keys.iter().any(|key| table.contains_key(key)) {
        return Err(ConfigMigrationError::Declaration {
            index,
            problem: DeclarationProblem::TransformLeftKey,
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
    if plan.env_prefix.is_empty() {
        return Err(ConfigMigrationError::EmptyEnvironmentPrefix);
    }
    for (index, migration) in plan.migrations.iter().enumerate() {
        let problem = match migration {
            ConfigMigration::Rename { from, to } if from.is_empty() || to.is_empty() => {
                DeclarationProblem::EmptyKeyPath
            }
            ConfigMigration::Rename { from, to } if from == to => DeclarationProblem::SameKey,
            ConfigMigration::Remove { key: [], .. } => DeclarationProblem::EmptyKeyPath,
            ConfigMigration::Transform(transform) if transform.keys.is_empty() => {
                DeclarationProblem::NoKeys
            }
            ConfigMigration::Rename { .. }
            | ConfigMigration::Remove { .. }
            | ConfigMigration::Transform(_) => continue,
        };
        return Err(ConfigMigrationError::Declaration { index, problem });
    }
    Ok(())
}

/// Refuses an environment variable that sets an old key: environment variables are never
/// rewritten. Runs after [`check_declarations`], so no key path is empty.
fn refuse_environment(
    plan: &ConfigMigrations<'_>,
    env_sets_key: &impl Fn(&[&str]) -> bool,
) -> Result<(), ConfigMigrationError> {
    let refused = |key: ConfigKeyPath, fix: EnvironmentFix| {
        Err(ConfigMigrationError::Environment {
            key,
            name: key.variable(plan.env_prefix),
            fix,
        })
    };
    for migration in plan.migrations {
        match migration {
            ConfigMigration::Rename { from, to } if env_sets_key(from) => {
                if let (Some(from), Some(to)) = (ConfigKeyPath::of(from), ConfigKeyPath::of(to)) {
                    return refused(
                        from,
                        EnvironmentFix::Renamed {
                            to,
                            name: to.variable(plan.env_prefix),
                        },
                    );
                }
            }
            ConfigMigration::Remove { key, reason } if env_sets_key(key) => {
                if let Some(key) = ConfigKeyPath::of(key) {
                    return refused(key, EnvironmentFix::Removed { reason });
                }
            }
            ConfigMigration::Transform(transform) => {
                for key in transform.keys {
                    let key = in_table(transform.table, key);
                    if env_sets_key(&key.segments()) {
                        return refused(
                            key,
                            EnvironmentFix::Replaced {
                                replacement: transform.replacement,
                            },
                        );
                    }
                }
            }
            ConfigMigration::Rename { .. } | ConfigMigration::Remove { .. } => {}
        }
    }
    Ok(())
}

const fn in_table(table: &'static [&'static str], key: &'static str) -> ConfigKeyPath {
    ConfigKeyPath { table, key }
}

#[cfg(test)]
mod tests;
