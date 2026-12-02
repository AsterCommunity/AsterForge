//! Generated secret keys written back to the product's `config.toml`.
//!
//! On first start a product needs stable secrets (signing keys, encryption
//! master keys) that nobody configured. [`ensure_generated_secrets`] fills in
//! each missing one with a freshly generated value and persists it to the
//! configuration file, so the next start reads the same value:
//!
//! - A secret supplied through its environment override is never written
//!   back (the operator chose where it lives).
//! - Existing keys, comments and formatting are kept (`toml_edit`).
//! - The write is atomic: a private temporary file in the same directory is
//!   synced and renamed over the configuration, so a crash leaves either the
//!   old or the new file, never a torn one. A sidecar `<file>.lock` file
//!   serializes concurrent starts: the first one generates and writes, the
//!   others re-read under the lock and find the keys present.
//! - On Unix the written file is mode `0600`. On Windows the file inherits
//!   the directory's ACL; restrict the directory instead.
//! - When nothing is missing the file is only read: no lock file is created,
//!   and read-only mounts, symlinks and unwritable directories are fine.
//! - When something must be written, the configuration must be a regular
//!   file without other hard links (not detected on Windows, where std has
//!   no stable link count), and must not be read-only: replacing a
//!   symlink or a hard-linked file would silently detach it, and a read-only
//!   file signals the operator does not want it changed. Each case is a typed
//!   error.
//! - Inline tables (`auth = { ... }`) are read and extended like standard
//!   ones; missing tables are created as standard tables.
//! - After the rename, the directory is synced; if that sync fails the call
//!   still succeeds (the file is replaced) and logs a warning, so a crash
//!   right after may lose the new file and regenerate the secret on the next
//!   start.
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
    /// Produces a new value (for an encryption key,
    /// `aster_forge_crypto::MasterKey::generate()`).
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
    /// The configuration file's content after the call: load configuration
    /// from it, so the values used are exactly the ones persisted.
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
#[non_exhaustive]
pub enum GeneratedSecretsError {
    /// Reading, locking or writing a file failed.
    #[error("failed to {operation} {}: {source}", path.display())]
    Io {
        /// What was being done.
        operation: &'static str,
        /// The file involved.
        path: PathBuf,
        /// The underlying error.
        #[source]
        source: std::io::Error,
    },
    /// The configuration is not valid TOML.
    #[error("{} is not valid TOML (at {position}; values redacted)", path.display())]
    InvalidToml {
        /// The configuration file.
        path: PathBuf,
        /// Byte range of the problem, when known.
        position: String,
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
/// is not a table. Nothing is written in that case.
pub fn ensure_generated_secrets(
    path: &Path,
    secrets: &[GeneratedSecret<'_>],
    env_is_set: impl Fn(&str) -> bool,
) -> Result<GeneratedSecretsReport, GeneratedSecretsError> {
    // Fast path without the lock: when nothing is missing there is nothing
    // to write, so a read-only mount, a symlinked file or an unwritable
    // directory is fine. Renames are atomic, so this read sees a whole file.
    // Only regular files (or symlinks to one) are read: opening a FIFO would
    // block startup before any check could refuse it.
    let content = match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => {
            Some(std::fs::read_to_string(path).map_err(|source| io_error("read", path, source))?)
        }
        Ok(_) => {
            return Err(GeneratedSecretsError::NotARegularFile {
                path: path.to_path_buf(),
            });
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(source) => return Err(io_error("inspect", path, source)),
    };
    let document = parse(path, content.as_deref().unwrap_or_default())?;
    if !any_missing(&document, secrets, &env_is_set, path)? {
        // Nothing to write, even for a missing file (every secret overridden
        // or none requested): no lock file, no write access needed.
        return Ok(GeneratedSecretsReport {
            content: content.unwrap_or_default(),
            written: Vec::new(),
        });
    }

    let lock_path = sidecar(path, ".lock");
    let lock = private_options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|source| io_error("open lock", &lock_path, source))?;
    lock.lock()
        .map_err(|source| io_error("lock", &lock_path, source))?;

    // Under the lock: re-read, since another start may have written first.
    let existing = read_existing(path)?;
    let mut document = parse(path, existing.as_deref().unwrap_or_default())?;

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
    if !written.is_empty() {
        replace_atomically(path, &content)?;
        tracing::info!(
            count = written.len(),
            keys = ?written,
            path = %path.display(),
            "generated missing secrets and wrote them to the configuration"
        );
    }
    drop(lock);
    Ok(GeneratedSecretsReport { content, written })
}

fn parse(path: &Path, content: &str) -> Result<DocumentMut, GeneratedSecretsError> {
    content
        .parse::<DocumentMut>()
        .map_err(|error| GeneratedSecretsError::InvalidToml {
            path: path.to_path_buf(),
            position: error.span().map_or_else(
                || "position unavailable".to_string(),
                |span| format!("bytes {}..{}", span.start, span.end),
            ),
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

fn read_existing(path: &Path) -> Result<Option<String>, GeneratedSecretsError> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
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
    std::fs::read_to_string(path)
        .map(Some)
        .map_err(|source| io_error("read", path, source))
}

#[cfg(unix)]
fn hard_link_count(metadata: &std::fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt as _;
    metadata.nlink()
}

/// Windows exposes the link count only through an unstable std API, so other
/// hard links are not detected there (documented limitation).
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

/// Writes `content` to a private temporary file next to `path`, syncs it and
/// renames it over `path`, then syncs the directory on Unix.
fn replace_atomically(path: &Path, content: &str) -> Result<(), GeneratedSecretsError> {
    let temporary = sidecar(
        path,
        &format!(
            ".tmp-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_nanos())
        ),
    );
    // A name clash fails here before anything is ours to clean up; only a
    // file this call created is removed on a later failure.
    let mut file: File = private_options()
        .write(true)
        .create_new(true)
        .open(&temporary)
        .map_err(|source| io_error("create", &temporary, source))?;
    let result = (|| {
        file.write_all(content.as_bytes())
            .and_then(|()| file.sync_all())
            .map_err(|source| io_error("write", &temporary, source))?;
        std::fs::rename(&temporary, path).map_err(|source| io_error("replace", path, source))?;
        sync_parent(path);
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

#[cfg(unix)]
fn sync_parent(path: &Path) {
    if let Err(error) = File::open(parent_dir(path)).and_then(|directory| directory.sync_all()) {
        tracing::warn!(%error, "could not sync the configuration directory");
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

#[cfg(not(unix))]
fn sync_parent(_path: &Path) {}

fn private_options() -> OpenOptions {
    #[cfg_attr(not(unix), expect(unused_mut, reason = "only Unix sets a mode"))]
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options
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
