//! Generated secret keys written back to the product's `config.toml`.
//!
//! On first start a product needs stable secrets (signing keys, encryption
//! master keys) that nobody configured. [`ensure_generated_secrets`] fills in
//! each missing one with a freshly generated value and persists it to the
//! configuration file, so the next start reads the same value:
//!
//! - A secret supplied through its environment override is never written
//!   back (the operator chose where it lives).
//! - Existing keys, comments and formatting are kept: `toml_edit` edits the
//!   parsed document and serializes it again, which keeps ordinary layouts
//!   as they were but is not a byte-for-byte guarantee (for example,
//!   interleaved dotted keys may be regrouped).
//! - The write is atomic and durable: a private temporary file in the same
//!   directory is written, synced and renamed over the configuration, then
//!   (on Unix) the directory is synced, so a crash leaves either the old or
//!   the new file, never a torn one. If that directory sync fails, the call
//!   fails with `DirectorySync`: the secrets were generated, but whether
//!   they survive a crash is unknown, so they must not be used. A sidecar `<file>.lock` file
//!   serializes concurrent starts: the first one generates and writes, the
//!   others re-read under the lock and find the keys present. The writer
//!   holds the lock until after the directory sync.
//! - A start that finds nothing missing does not take the exclusive lock.
//!   If the lock file exists (a writer has run), it waits on a shared lock,
//!   reads again and syncs the directory (Unix), so it never uses a key another
//!   start has renamed in but not yet made durable, even if that start
//!   crashed between its rename and its directory sync. The same holds for a
//!   start that finds the file complete under the exclusive lock. The lock
//!   file sits next to the resolved target, so every spelling of the path
//!   (relative, absolute, through a symlink) shares it.
//! - On Unix the written file and the lock file are exactly mode `0600`,
//!   set through the handle whatever the umask. On Windows the file inherits
//!   the directory's ACL; restrict the directory instead. Windows has no
//!   directory sync (std cannot open a directory there); the file itself is
//!   still synced.
//! - When nothing is missing the file is only read: no lock file is created,
//!   and read-only mounts, symlinks and unwritable directories are fine. The
//!   same holds when another start completed the file while this one waited
//!   for the lock.
//! - When something must be written, the configuration must be a regular
//!   file without other hard links, and must not be read-only: replacing a
//!   symlink or a hard-linked file would silently detach it, and a read-only
//!   file signals the operator does not want it changed. Each case is a typed
//!   error.
//! - Known limitation on Windows: other hard links are not detected, because
//!   std's link count (`MetadataExt::number_of_links`) is unstable there and
//!   Forge does not call the Win32 API through unsafe code. Writing through a
//!   hard-linked configuration on Windows replaces this name only and leaves
//!   the other links holding the old content.
//! - An empty value counts as missing and is replaced in place. A product
//!   whose existing data may be sealed with an empty key must refuse that
//!   configuration before calling this (`MasterKey::new` already refuses an
//!   empty key for anything sealed from now on).
//! - Inline tables (`auth = { ... }`) are read and extended like standard
//!   ones; missing tables are created as standard tables.
//! - A reader's directory sync (before using a file another start wrote)
//!   only logs a warning when it fails and the configuration is still used:
//!   on a read-only mount no rename can be pending, and the keys were made
//!   durable or refused by their writer.
//! - When the lock file cannot be created (an unwritable directory) and the
//!   configuration itself would also refuse the write (read-only, a link),
//!   the configuration's error is reported, not the lock's.
//! - Values never reach logs or errors.

use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};

use toml_edit::{DocumentMut, Item, Table, TableLike, value};

/// One secret the product generates when it is missing.
pub struct GeneratedSecret<'a> {
    /// Path of tables holding the key, such as `["auth"]`.
    pub table: &'a [&'a str],
    /// The key, such as `"mfa_secret_key"`.
    pub key: &'a str,
    /// The environment variable that overrides it, such as
    /// `"ASTER__AUTH__MFA_SECRET_KEY"`; when set, nothing is written back.
    pub env_var: &'a str,
    /// Produces a new value; for an encryption key,
    /// `&|| aster_forge_crypto::MasterKey::generate().expose_secret().to_owned()`.
    pub generate: &'a dyn Fn() -> String,
}

impl std::fmt::Debug for GeneratedSecret<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("GeneratedSecret")
            .field("table", &self.table)
            .field("key", &self.key)
            .field("env_var", &self.env_var)
            .finish_non_exhaustive()
    }
}

/// Outcome of [`ensure_generated_secrets`].
#[derive(Clone)]
pub struct GeneratedSecretsReport {
    content: String,
    written: Vec<String>,
}

impl GeneratedSecretsReport {
    /// The configuration file's content after the call. Load configuration
    /// from it, then apply environment overrides as usual: it holds the
    /// file's values, never an override's. Loading it (rather than reading
    /// the file again) guarantees that a secret generated by this call is
    /// the one persisted.
    #[must_use]
    pub fn content(&self) -> &str {
        &self.content
    }

    /// Dotted names (`auth.mfa_secret_key`) of the secrets this call
    /// generated and wrote; empty when nothing was missing.
    #[must_use]
    pub fn written(&self) -> &[String] {
        &self.written
    }
}

impl std::fmt::Debug for GeneratedSecretsReport {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("GeneratedSecretsReport")
            .field("written", &self.written)
            .finish_non_exhaustive()
    }
}

/// Why [`ensure_generated_secrets`] failed. Never contains secret values or
/// file content.
#[derive(Debug, thiserror::Error)]
pub enum GeneratedSecretsError {
    /// Reading, locking or writing a file failed.
    #[error("failed to {operation} {}", path.display())]
    Io {
        /// What was being done.
        operation: &'static str,
        /// The file involved.
        path: PathBuf,
        /// The underlying error.
        #[source]
        source: std::io::Error,
    },
    /// The configuration is not valid TOML. The parser's message quotes the file, which holds
    /// secrets, so only the position is kept.
    #[error("{} is not valid TOML ({}; values redacted)", path.display(), TomlPosition(span.as_ref()))]
    InvalidToml {
        /// The configuration file.
        path: PathBuf,
        /// Byte range of the problem, when known.
        span: Option<std::ops::Range<usize>>,
    },
    /// A table on a secret's path exists but is not a table.
    #[error("`{name}` in {} must be a table", path.display())]
    NotATable {
        /// The configuration file.
        path: PathBuf,
        /// Dotted name of the offending item.
        name: String,
    },
    /// The configuration is a symlink, has other hard links, or is not a
    /// regular file.
    #[error("{} must be a regular file without links", path.display())]
    NotARegularFile {
        /// The configuration file.
        path: PathBuf,
    },
    /// The configuration file is read-only.
    #[error("{} is read-only; generated secrets cannot be persisted", path.display())]
    ReadOnly {
        /// The configuration file.
        path: PathBuf,
    },
    /// Generated secrets were written and the configuration replaced, but
    /// syncing its directory failed: whether the new file survives a crash is
    /// unknown, so the secrets must not be used yet. Restarting retries the
    /// sync.
    #[error(
        "the configuration in {} was replaced with generated secrets, but syncing the directory \
         failed, so they may not survive a crash",
        directory.display()
    )]
    DirectorySync {
        /// The directory that could not be synced.
        directory: PathBuf,
        /// The underlying error.
        #[source]
        source: std::io::Error,
    },
}

/// Renders [`GeneratedSecretsError::InvalidToml`]'s byte range.
struct TomlPosition<'a>(Option<&'a std::ops::Range<usize>>);

impl std::fmt::Display for TomlPosition<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            Some(span) => write!(formatter, "at bytes {}..{}", span.start, span.end),
            None => formatter.write_str("position unavailable"),
        }
    }
}

/// Fills in every missing secret of `secrets` in the configuration at `path`
/// and persists them, unless the secret's environment override is set.
///
/// `env_is_set` reports whether an environment variable is set (pass
/// `|name| std::env::var_os(name).is_some()`); it is a parameter so tests do
/// not touch the process environment. A missing file is created holding only
/// the generated secrets. Blocks while another process holds the lock, so
/// call it at startup, before the async runtime serves requests.
///
/// # Errors
///
/// Returns a [`GeneratedSecretsError`] when the file cannot be read, locked,
/// parsed or replaced, is a link or read-only, or a table on a secret's path
/// is not a table. The configuration file is not replaced in that case; the
/// sidecar `<file>.lock` may already have been created and is left in place.
/// The one exception is [`GeneratedSecretsError::DirectorySync`]: the file was
/// replaced, but its durability is unknown, so the secrets must not be used.
pub fn ensure_generated_secrets(
    path: &Path,
    secrets: &[GeneratedSecret<'_>],
    env_is_set: impl Fn(&str) -> bool,
) -> Result<GeneratedSecretsReport, GeneratedSecretsError> {
    ensure_with_pauses(path, secrets, env_is_set, &mut Pauses::default())
}

/// Test pause points of [`ensure_generated_secrets`], so tests can order
/// concurrent starts deterministically. Production passes no-ops.
#[derive(Default)]
struct Pauses<'a> {
    /// After the lock-free read found something missing, before the lock.
    before_lock: Option<Box<dyn FnOnce() + 'a>>,
    /// After the rename, before the directory sync, while the lock is held.
    after_rename: Option<Box<dyn FnOnce() + 'a>>,
    /// After the directory sync, before the lock is released.
    after_sync: Option<Box<dyn FnOnce() + 'a>>,
    /// On the read path, when the shared lock was found held by a writer,
    /// before waiting for it.
    shared_lock_contended: Option<Box<dyn FnOnce() + 'a>>,
    /// Makes every directory sync fail, to test both failure policies.
    #[cfg(test)]
    fail_directory_sync: bool,
}

impl Pauses<'_> {
    fn run(pause: &mut Option<Box<dyn FnOnce() + '_>>) {
        if let Some(pause) = pause.take() {
            pause();
        }
    }
}

fn ensure_with_pauses(
    path: &Path,
    secrets: &[GeneratedSecret<'_>],
    env_is_set: impl Fn(&str) -> bool,
    pauses: &mut Pauses<'_>,
) -> Result<GeneratedSecretsReport, GeneratedSecretsError> {
    for secret in secrets.iter().filter(|secret| env_is_set(secret.env_var)) {
        aster_forge_logging::debug!(
            key = %dotted(secret.table, secret.key),
            env_var = secret.env_var,
            "generated secret skipped: its environment override supplies it"
        );
    }
    // Fast path without the exclusive lock: when nothing is missing there is
    // nothing to write, so a read-only mount, a symlinked file or an
    // unwritable directory is fine. Renames are atomic, so this read sees a
    // whole file.
    let content = read_config(path)?;
    if !any_missing(
        &parse(path, content.as_deref().unwrap_or_default())?,
        secrets,
        &env_is_set,
        path,
    )? {
        // Absent and nothing to generate: nothing was ever written, so there
        // is nothing to wait for and no lock to resolve.
        let Some(content) = content else {
            return Ok(unchanged(String::new()));
        };
        // A writer may have renamed its file in but not yet synced the
        // directory: then the key is visible but not yet durable. A writer
        // creates the lock file before it renames and holds the lock until
        // after the directory sync, and the lock file is never removed, so
        // if this read can see a written key, the lock file exists. Wait for
        // any writer through a shared lock, then read again. The lock file
        // sits next to the resolved target, so a symlinked or differently
        // spelled path finds the writer's lock.
        let lock_path = lock_path(path)?;
        let lock = match File::open(&lock_path) {
            Ok(lock) => lock,
            // No writer has ever run: nothing is in flight.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(unchanged(content));
            }
            Err(source) => return Err(io_error("open lock", &lock_path, source)),
        };
        match lock.try_lock_shared() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                Pauses::run(&mut pauses.shared_lock_contended);
                lock.lock_shared()
                    .map_err(|source| io_error("lock", &lock_path, source))?;
            }
            Err(std::fs::TryLockError::Error(source)) => {
                return Err(io_error("lock", &lock_path, source));
            }
        }
        let content = read_config(path)?;
        if !any_missing(
            &parse(path, content.as_deref().unwrap_or_default())?,
            secrets,
            &env_is_set,
            path,
        )? {
            sync_before_use(path, pauses);
            return Ok(unchanged(content.unwrap_or_default()));
        }
        // The file changed under us (a secret was removed): write it back.
    }

    Pauses::run(&mut pauses.before_lock);
    let lock_path = lock_path(path)?;
    let lock = match open_private(&lock_path, false) {
        Ok(lock) => lock,
        Err(source) => {
            let error = io_error("open lock", &lock_path, source);
            return Err(classify_lock_failure(path, secrets, &env_is_set, error));
        }
    };
    lock.lock()
        .map_err(|source| io_error("lock", &lock_path, source))?;

    // Under the lock: re-read, since another start may have written first.
    // If it has, the configuration is complete and is used as it is, even if
    // it has become read-only or a link meanwhile; the write preconditions
    // apply only when this call must write.
    let existing = read_config(path)?;
    let mut document = parse(path, existing.as_deref().unwrap_or_default())?;
    if !any_missing(&document, secrets, &env_is_set, path)? {
        sync_before_use(path, pauses);
        return Ok(unchanged(existing.unwrap_or_default()));
    }
    check_writable(path)?;

    let mut written = Vec::new();
    for secret in secrets {
        if env_is_set(secret.env_var) {
            continue;
        }
        let table = table_mut(&mut document, secret.table, path)?;
        if is_present(table.get(secret.key)) {
            continue;
        }
        let generated = value((secret.generate)());
        match table.get_mut(secret.key) {
            // An empty value counts as missing and is replaced where it
            // stands: the key and its comments stay, and the new value takes
            // over the old one's surrounding whitespace and trailing comment.
            Some(item) => {
                let decor = item.as_value().map(|old| old.decor().clone());
                *item = generated;
                if let (Some(decor), Some(new)) = (decor, item.as_value_mut()) {
                    *new.decor_mut() = decor;
                }
            }
            None => {
                table.insert(secret.key, generated);
            }
        }
        written.push(dotted(secret.table, secret.key));
    }

    let content = document.to_string();
    persist(path, &content, pauses)?;
    aster_forge_logging::info!(
        generated = written.len(),
        keys = ?written,
        config_file = %path.display(),
        "generated missing secrets and wrote them to the configuration"
    );
    // Held until after the directory sync, so lock-free readers wait for a
    // durable file (see the fast path).
    drop(lock);
    Ok(GeneratedSecretsReport { content, written })
}

const fn unchanged(content: String) -> GeneratedSecretsReport {
    GeneratedSecretsReport {
        content,
        written: Vec::new(),
    }
}

/// The lock file could not be opened (typically: the directory is not
/// writable). If the configuration itself would refuse the write, report
/// that instead, so a read-only file is named as such; a file completed by
/// another start meanwhile is not refused here (the lock error stands).
fn classify_lock_failure(
    path: &Path,
    secrets: &[GeneratedSecret<'_>],
    env_is_set: &impl Fn(&str) -> bool,
    lock_error: GeneratedSecretsError,
) -> GeneratedSecretsError {
    let still_missing = read_config(path)
        .and_then(|content| parse(path, content.as_deref().unwrap_or_default()))
        .and_then(|document| any_missing(&document, secrets, env_is_set, path));
    match still_missing {
        Ok(true) => check_writable(path).err().unwrap_or(lock_error),
        _ => lock_error,
    }
}

/// The sidecar lock of the configuration's resolved target, so every
/// spelling of the path (relative, absolute, through a symlink or a
/// symlinked directory) shares one lock. A missing file resolves through its
/// directory.
fn lock_path(path: &Path) -> Result<PathBuf, GeneratedSecretsError> {
    let resolved = match std::fs::canonicalize(path) {
        Ok(resolved) => resolved,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let directory = std::fs::canonicalize(parent_dir(path))
                .map_err(|source| io_error("resolve", parent_dir(path), source))?;
            directory.join(path.file_name().unwrap_or_default())
        }
        Err(source) => return Err(io_error("resolve", path, source)),
    };
    Ok(sidecar(&resolved, ".lock"))
}

/// Before a start uses a complete configuration that another start may have
/// written, syncs the directory holding its resolved target: a writer that
/// crashed between its rename and its directory sync left the rename
/// undurable. Unlike the writer's own sync, a failure here (for example on a
/// read-only mount, where no rename can be pending) is logged and the
/// configuration is still used.
fn sync_before_use(path: &Path, pauses: &Pauses<'_>) {
    let synced = std::fs::canonicalize(path)
        .and_then(|resolved| sync_directory(parent_dir(&resolved), pauses));
    if let Err(error) = synced {
        aster_forge_logging::warn!(
            error = &error as &dyn std::error::Error,
            "could not sync the configuration directory before using it"
        );
    }
}

/// Reads the configuration when it is a regular file (or a symlink to one);
/// `None` when it does not exist. Anything else is refused before it is
/// opened: opening a FIFO would block startup.
fn read_config(path: &Path) -> Result<Option<String>, GeneratedSecretsError> {
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => std::fs::read_to_string(path)
            .map(Some)
            .map_err(|source| io_error("read", path, source)),
        Ok(_) => Err(GeneratedSecretsError::NotARegularFile {
            path: path.to_path_buf(),
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(io_error("inspect", path, source)),
    }
}

fn parse(path: &Path, content: &str) -> Result<DocumentMut, GeneratedSecretsError> {
    content
        .parse::<DocumentMut>()
        .map_err(|error| GeneratedSecretsError::InvalidToml {
            path: path.to_path_buf(),
            span: error.span(),
        })
}

/// Whether any secret without an environment override is absent.
fn any_missing(
    document: &DocumentMut,
    secrets: &[GeneratedSecret<'_>],
    env_is_set: &impl Fn(&str) -> bool,
    file: &Path,
) -> Result<bool, GeneratedSecretsError> {
    for secret in secrets {
        if env_is_set(secret.env_var) {
            continue;
        }
        let mut table: Option<&dyn TableLike> = Some(document.as_table());
        for (depth, name) in secret.table.iter().enumerate() {
            table =
                match table.and_then(|table| table.get(name)) {
                    None => None,
                    Some(item) => Some(item.as_table_like().ok_or_else(|| {
                        GeneratedSecretsError::NotATable {
                            path: file.to_path_buf(),
                            name: secret.table[..=depth].join("."),
                        }
                    })?),
                };
        }
        if !is_present(table.and_then(|table| table.get(secret.key))) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether a configured secret is set: present and not an empty string.
fn is_present(item: Option<&toml_edit::Item>) -> bool {
    item.is_some_and(|item| item.as_str() != Some(""))
}

/// The write preconditions: an existing configuration must be a regular file
/// (not a symlink), without other hard links, and not read-only.
fn check_writable(path: &Path) -> Result<(), GeneratedSecretsError> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(source) => return Err(io_error("inspect", path, source)),
    };
    if !metadata.file_type().is_file() || hard_link_count(&metadata) > 1 {
        return Err(GeneratedSecretsError::NotARegularFile {
            path: path.to_path_buf(),
        });
    }
    if metadata.permissions().readonly() {
        return Err(GeneratedSecretsError::ReadOnly {
            path: path.to_path_buf(),
        });
    }
    Ok(())
}

#[cfg(unix)]
fn hard_link_count(metadata: &std::fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt as _;
    metadata.nlink()
}

/// Windows exposes the link count only through an unstable std API, so other
/// hard links are not detected there: a documented, accepted limitation (no
/// unsafe FFI to `GetFileInformationByHandle`).
#[cfg(not(unix))]
fn hard_link_count(_metadata: &std::fs::Metadata) -> u64 {
    1
}

/// The table at `path_in_file`, created as standard tables where missing.
/// Existing inline tables (`auth = { ... }`) are used as they are.
fn table_mut<'d>(
    document: &'d mut DocumentMut,
    path_in_file: &[&str],
    file: &Path,
) -> Result<&'d mut dyn TableLike, GeneratedSecretsError> {
    let mut table: &mut dyn TableLike = document.as_table_mut();
    for (depth, name) in path_in_file.iter().enumerate() {
        let item = table.entry(name).or_insert(Item::Table(Table::new()));
        table = item
            .as_table_like_mut()
            .ok_or_else(|| GeneratedSecretsError::NotATable {
                path: file.to_path_buf(),
                name: path_in_file[..=depth].join("."),
            })?;
    }
    Ok(table)
}

fn dotted(table: &[&str], key: &str) -> String {
    table
        .iter()
        .copied()
        .chain(std::iter::once(key))
        .collect::<Vec<_>>()
        .join(".")
}

/// The one durable write-back: a private temporary file next to `path`
/// (exactly `0600` on Unix, whatever the umask), written and synced, renamed
/// over `path`, then the directory synced. Every write path goes through it.
///
/// A failure before the rename leaves `path` untouched and removes the
/// temporary file. A failed directory sync is
/// [`GeneratedSecretsError::DirectorySync`]: the file is replaced but may not
/// survive a crash. On Windows there is no directory sync (std cannot open a
/// directory there); the file itself is still synced.
fn persist(
    path: &Path,
    content: &str,
    pauses: &mut Pauses<'_>,
) -> Result<(), GeneratedSecretsError> {
    // A random name: unique across processes and calls, whatever the clock reads.
    let temporary = sidecar(
        path,
        &format!(
            ".tmp-{}-{}",
            std::process::id(),
            aster_forge_utils::id::new_uuid()
        ),
    );
    // A name clash fails here before anything is ours to clean up; only a
    // file this call created is removed on a later failure.
    let mut file =
        open_private(&temporary, true).map_err(|source| io_error("create", &temporary, source))?;
    let replaced = file
        .write_all(content.as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(|source| io_error("write", &temporary, source))
        .and_then(|()| {
            std::fs::rename(&temporary, path).map_err(|source| io_error("replace", path, source))
        });
    if let Err(error) = replaced {
        let _ = std::fs::remove_file(&temporary);
        return Err(error);
    }
    Pauses::run(&mut pauses.after_rename);
    let directory = parent_dir(path);
    sync_directory(directory, pauses).map_err(|source| GeneratedSecretsError::DirectorySync {
        directory: directory.to_path_buf(),
        source,
    })?;
    Pauses::run(&mut pauses.after_sync);
    Ok(())
}

/// Syncs a directory, making a rename in it durable. A no-op on Windows.
fn sync_directory(directory: &Path, pauses: &Pauses<'_>) -> std::io::Result<()> {
    #[cfg(test)]
    if pauses.fail_directory_sync {
        return Err(std::io::Error::other("injected directory sync failure"));
    }
    #[cfg(not(test))]
    let _ = pauses;
    #[cfg(unix)]
    {
        File::open(directory)?.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = directory;
        Ok(())
    }
}

/// The directory holding `path`; a bare file name lives in the current
/// directory (its `parent()` is empty).
fn parent_dir(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

/// Opens a private file for reading and writing: a new one (`create_new`) or
/// an existing or new one. On Unix it is set to exactly `0600` through the
/// handle before anything is written, so a restrictive umask can neither
/// widen nor narrow it (a file the owner cannot read would fail the next
/// start). On Windows the file inherits the directory's ACL.
fn open_private(path: &Path, create_new: bool) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    if create_new {
        options.create_new(true);
    } else {
        options.create(true).truncate(false);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        use std::os::unix::fs::PermissionsExt as _;
        options.mode(0o600);
        let file = options.open(path)?;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        Ok(file)
    }
    #[cfg(not(unix))]
    {
        options.open(path)
    }
}

/// `<dir>/<file name><suffix>`.
fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    path.with_file_name(name)
}

fn io_error(operation: &'static str, path: &Path, source: std::io::Error) -> GeneratedSecretsError {
    GeneratedSecretsError::Io {
        operation,
        path: path.to_path_buf(),
        source,
    }
}

#[cfg(test)]
mod tests;
