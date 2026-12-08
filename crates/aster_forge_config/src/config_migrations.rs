//! Declared migrations of the product's `config.toml`: renamed, reshaped and removed keys.
//!
//! A product that renames or reshapes a configuration key declares the change once, as a
//! [`ConfigMigration`], and [`migrate_config`] applies it to the operator's file at startup,
//! before the configuration is loaded and validated, instead of refusing to start and asking for
//! a manual edit on every instance. The primitives:
//!
//! - [`ConfigMigration::Rename`] moves a key's value (and its comments) to a new key. Both set is
//!   a conflict: startup is refused and the operator keeps one.
//! - [`ConfigMigration::Remove`] deletes a key that no longer means anything; the report gives the
//!   reason.
//! - [`ConfigMigration::Transform`] hands one table to a product function
//!   ([`SectionTransform`]) that replaces old keys with their new shape, or refuses a value it
//!   cannot carry over.
//!
//! Migrations apply in the declared order, each to the result of the ones before it, and only
//! where they match: a file that already has the new shape is read and left alone, so the step
//! runs on every start. When something applies, the previous content is first saved to
//! `<file>.bak-<UTC timestamp>` (private, next to the file), then the file is rewritten through
//! [`config_file`]'s write path (comments kept, sidecar lock, atomic and
//! durable replace, links and read-only files refused).
//!
//! [`migrate_config`] runs before the configuration is loaded, so before logging is set up from
//! it, and it logs nothing: what it did comes back as a [`ConfigMigrationReport`], each applied
//! migration by key path (never a value) and the backup's path. The product prints the report to
//! the operator (its `Display`, on stderr) before it starts logging. A load that must not change
//! the file (a read-only CLI check) uses [`migrate_config_read_only`], which reads the file and
//! migrates its content in memory.
//!
//! Environment variables are never rewritten: a variable that sets an old key refuses startup with
//! [`ConfigMigrationError::Environment`], which names what replaces it. Whether the environment
//! sets a key is the product's question, answered by its own mapping; [`EnvironmentKeys`](crate::environment::EnvironmentKeys) answers
//! it as config-rs's `Environment` source reads the variables. Every refusal names the
//! keys that need a manual edit.
//!
//! A product's declarations are compatibility paths for configurations older releases wrote, so
//! each carries the 1.0 removal marker with its condition (#399); the mechanism itself is not
//! one.

use std::path::{Path, PathBuf};

use toml_edit::{DocumentMut, Entry, Key, TableLike};

use crate::config_file::{self, ConfigFileError, Pauses, Rewrite};

mod logging;

pub use logging::LEGACY_LOGGING_OUTPUTS;

use crate::environment::ENVIRONMENT_SEPARATOR;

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

/// The function a [`ConfigMigration::Transform`] runs on its table.
pub type TransformFn = dyn Fn(&mut dyn TableLike) -> Result<(), TransformRefusal>;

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
    pub transform: &'static TransformFn,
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

/// What [`migrate_config`] did: the only record of it, since it runs before logging exists.
///
/// Its `Display` is the operator's message: one line per applied migration, one for the backup,
/// and one when the directory could not be synced before using a file another start wrote (see
/// [`unsynced_directory`](Self::unsynced_directory)). Print it to stderr at startup unless
/// [`is_empty`](Self::is_empty):
///
/// ```no_run
/// # fn run(report: aster_forge_config::config_migrations::ConfigMigrationReport) {
/// if !report.is_empty() {
///     eprintln!("{report}");
/// }
/// # }
/// ```
///
/// For a file `config.toml` that had `auth.mfa_secret_key`, it reads:
///
/// ```text
/// migrated config.toml: renamed auth.mfa_secret_key to auth.master_key
/// saved the previous config.toml as config.toml.bak-20261208T010203Z
/// ```
#[derive(Debug, Clone)]
pub struct ConfigMigrationReport {
    file: PathBuf,
    applied: Vec<String>,
    backup: Option<PathBuf>,
    unsynced_directory: Option<std::io::ErrorKind>,
}

impl ConfigMigrationReport {
    /// Whether there is nothing to tell the operator: no migration applied, and the directory
    /// sync before use (if any) succeeded. `Display` is empty then.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.applied.is_empty() && self.backup.is_none() && self.unsynced_directory.is_none()
    }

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

    /// Why syncing the configuration's directory failed when this start used a file another
    /// start had written, if it did (a read-only mount, for example). The file is used as it
    /// is; a writer that crashed between its rename and its sync may have left the change
    /// undurable.
    #[must_use]
    pub fn unsynced_directory(&self) -> Option<std::io::ErrorKind> {
        self.unsynced_directory
    }
}

impl std::fmt::Display for ConfigMigrationReport {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let file = self.file.display();
        let lines = self
            .applied
            .iter()
            .map(|change| format!("migrated {file}: {change}"))
            .chain(
                self.backup
                    .iter()
                    .map(|backup| format!("saved the previous {file} as {}", backup.display())),
            )
            .chain(
                self.unsynced_directory
                    .map(|kind| config_file::unsynced_directory_notice(&self.file, kind)),
            );
        for (index, line) in lines.enumerate() {
            if index > 0 {
                formatter.write_str("\n")?;
            }
            formatter.write_str(&line)?;
        }
        Ok(())
    }
}

/// What [`migrate_config_read_only`] produced: the migrated content, never written.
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
/// `|path| keys.sets(path)` with `keys` an [`EnvironmentKeys::from_process`](crate::environment::EnvironmentKeys::from_process), and `|_| false`
/// when it reads no environment. It is a parameter so tests do not touch the process
/// environment. `clock` names the backup. A missing
/// file needs no migration. Blocks while another process holds the configuration's lock.
///
/// It logs nothing (logging is not set up yet): print the returned report to the operator.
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
    clock: &dyn aster_forge_utils::time::TimeSource,
) -> Result<ConfigMigrationReport, ConfigMigrationError> {
    check_declarations(plan)?;
    refuse_environment(plan, &env_sets_key)?;
    let rewritten =
        config_file::rewrite(path, &Migrations(plan), Some(clock), &mut Pauses::default())?;
    Ok(ConfigMigrationReport {
        file: path.to_path_buf(),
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
/// mount or a linked file is fine.
///
/// ```no_run
/// use aster_forge_config::config_migrations::{ConfigMigrations, migrate_config_read_only};
/// use aster_forge_config::environment::EnvironmentKeys;
///
/// # fn load(path: &std::path::Path, plan: &ConfigMigrations<'_>) -> Result<(), Box<dyn std::error::Error>> {
/// let keys = EnvironmentKeys::from_process(plan.env_prefix);
/// // `None`: no file; load from the environment only, or refuse with the product's error.
/// let content = migrate_config_read_only(path, plan, |key| keys.sets(key))?
///     .map(|migrated| migrated.content().to_owned());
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
) -> Result<Option<MigratedContent>, ConfigMigrationError> {
    check_declarations(plan)?;
    refuse_environment(plan, &env_sets_key)?;
    config_file::refuse_interrupted_creation(path)?;
    let Some(config_file::ConfigFile { content, .. }) = config_file::read_config(path)? else {
        return Ok(None);
    };
    let mut document = config_file::parse(path, &content)?;
    let applied = Migrations(plan).run(&mut document, path)?;
    let content = if applied.is_empty() {
        content
    } else {
        document.to_string()
    };
    Ok(Some(MigratedContent { content, applied }))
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
    let Some(decor) = config_file::table(document, from.table, file)?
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
    if config_file::table(document, to.table, file)?.is_some_and(|table| table.contains_key(to.key))
    {
        return Err(conflict());
    }
    let Some(item) = config_file::existing_table_mut(document, from.table, file)?
        .and_then(|table| table.remove(from.key))
    else {
        return Ok(None);
    };
    let mut new_key = Key::new(to.key);
    *new_key.leaf_decor_mut() = decor;
    match config_file::table_mut(document, to.table, file)?.entry_format(&new_key) {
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
    let removed = config_file::existing_table_mut(document, key.table, file)?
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
    let Some(table) = config_file::existing_table_mut(document, transform.table, file)? else {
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
