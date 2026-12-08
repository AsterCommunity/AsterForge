//! The one write path for the product's `config.toml`.
//!
//! `generated_secrets` (feature `generated-secrets`) and `config_migrations` (feature
//! `config-migrations`) both rewrite the
//! configuration file at startup, and both go through this module:
//!
//! - Existing keys, comments and formatting are kept: `toml_edit` edits the parsed document and
//!   serializes it again, which keeps ordinary layouts as they were but is not a byte-for-byte
//!   guarantee (for example, interleaved dotted keys may be regrouped).
//! - The write is atomic and durable: a private temporary file in the same directory is written,
//!   synced and renamed over the configuration, then (on Unix) the directory is synced, so a
//!   crash leaves either the old or the new file, never a torn one. If that directory sync fails,
//!   the call fails with [`ConfigFileError::DirectorySync`]: the file was replaced, but whether it
//!   survives a crash is unknown, so what it holds must not be used. A sidecar `<file>.lock` file
//!   serializes concurrent starts: the first one writes, the others re-read under the lock and
//!   find nothing left to do. The writer holds the lock until after the directory sync.
//! - A start that finds nothing to write does not take the exclusive lock. If the lock file
//!   exists (a writer has run), it waits on a shared lock, reads again and syncs the directory
//!   (Unix), so it never uses a file another start has renamed in but not yet made durable, even
//!   if that start crashed between its rename and its directory sync. The same holds for a start
//!   that finds nothing to write under the exclusive lock. The lock file sits next to the
//!   resolved target, so every spelling of the path (relative, absolute, through a symlink)
//!   shares it.
//! - On Unix the written file and the lock file are exactly mode `0600`, set through the handle
//!   whatever the umask. On Windows the file inherits the directory's ACL; restrict the directory
//!   instead. Windows has no directory sync (std cannot open a directory there); the file itself
//!   is still synced.
//! - When nothing is written the file is only read: no lock file is created, and read-only
//!   mounts, symlinks and unwritable directories are fine. The same holds when another start
//!   completed the file while this one waited for the lock.
//! - What a missing file means is the change's decision: migrations have nothing to do,
//!   generated secrets create it from the product's template. Missing directories on its path are
//!   then created too, with the process's default permissions, and (on Unix) synced into their
//!   parents. A new file is published with a hard link, which never replaces anything: if
//!   something outside Forge (a deployment script, an older binary) created the file meanwhile,
//!   that file stays and the change is applied to it instead. Where the filesystem has no hard
//!   links (FAT, many SMB and FUSE mounts), the file is created in place instead, also never over
//!   anything, with a `<file>.creating` marker next to it until it is complete and durable: a
//!   start that finds the marker and the file refuses with [`ConfigFileError::Incomplete`]. On
//!   such a filesystem, a start that reads the file while another start creates it may also see
//!   it incomplete and fail; it succeeds when restarted.
//! - A writer removes the temporary files an interrupted writer left (`<file>.tmp-*`), under the
//!   lock and before it checks the file, so a file a crash left with a second name is writable
//!   again.
//! - When something must be written, the configuration must be a regular file without other hard
//!   links, and must not be read-only: replacing a symlink or a hard-linked file would silently
//!   detach it, and a read-only file signals the operator does not want it changed. Each case is
//!   a typed error.
//! - Known limitation on Windows: other hard links are not detected, because std's link count
//!   (`MetadataExt::number_of_links`) is unstable there and Forge does not call the Win32 API
//!   through unsafe code. Writing through a hard-linked configuration on Windows replaces this
//!   name only and leaves the other links holding the old content.
//! - A reader's directory sync (before using a file another start wrote) is only reported when
//!   it fails, and the configuration is still used: on a read-only mount no rename can be pending,
//!   and the file was made durable or refused by its writer.
//! - When the lock file cannot be created (an unwritable directory) and the configuration itself
//!   would also refuse the write (read-only, a link), the configuration's error is reported, not
//!   the lock's.
//! - Values never reach logs or errors.

use std::fs::{File, OpenOptions};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

use toml_edit::{DocumentMut, Item, Table, TableLike};

/// Why reading or rewriting the configuration file failed. Never contains values or file
/// content.
#[derive(Debug, thiserror::Error)]
pub enum ConfigFileError {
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
    /// A table on a key's path exists but is not a table.
    #[error("`{name}` in {} must be a table", path.display())]
    NotATable {
        /// The configuration file.
        path: PathBuf,
        /// Dotted name of the offending item.
        name: String,
    },
    /// The configuration is a symlink, has other hard links, or is not a regular file.
    #[error("{} must be a regular file without links", path.display())]
    NotARegularFile {
        /// The configuration file.
        path: PathBuf,
    },
    /// The configuration file is read-only, and it has to be rewritten.
    #[error("{} is read-only, and it has to be rewritten", path.display())]
    ReadOnly {
        /// The configuration file.
        path: PathBuf,
    },
    /// A start was interrupted while creating the configuration where the filesystem has no hard
    /// links, so the file may be incomplete. Delete it if it was never edited; if it is complete,
    /// delete the marker instead.
    #[error(
        "{} may be incomplete, because a start was interrupted while creating it: delete it if \
         it was never edited, or delete {} if it is complete",
        path.display(),
        marker.display()
    )]
    Incomplete {
        /// The configuration file.
        path: PathBuf,
        /// The marker `<file>.creating`.
        marker: PathBuf,
    },
    /// The configuration was replaced, but syncing its directory failed: whether the new file
    /// survives a crash is unknown, so what it holds must not be used yet. Restarting retries the
    /// sync.
    #[error(
        "the configuration in {} was replaced, but syncing the directory failed, so the change \
         may not survive a crash",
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

/// Renders the byte range of a TOML error.
pub(crate) struct TomlPosition<'a>(pub(crate) Option<&'a std::ops::Range<usize>>);

impl std::fmt::Display for TomlPosition<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            Some(span) => write!(formatter, "at bytes {}..{}", span.start, span.end),
            None => formatter.write_str("position unavailable"),
        }
    }
}

/// One kind of change to the configuration document: what [`rewrite`] checks and applies.
pub(crate) trait Rewrite {
    /// The caller's error, which holds a [`ConfigFileError`].
    type Error: From<ConfigFileError>;
    /// What [`Self::apply`] reports it did.
    type Applied;

    /// Whether `document` (`None`: there is no file) needs a write. It may run on every start and
    /// on a file another start is about to replace, so it must not generate anything.
    fn needed(&self, document: Option<&DocumentMut>, file: &Path) -> Result<bool, Self::Error>;

    /// The document to write, under the exclusive lock, after [`Self::needed`] returned `true`
    /// for `document`.
    fn apply(
        &self,
        document: Option<DocumentMut>,
        file: &Path,
    ) -> Result<(DocumentMut, Self::Applied), Self::Error>;
}

/// The configuration as [`read_config`] read it.
pub(crate) struct ConfigFile {
    pub(crate) content: String,
    /// The open file `content` came from, so its mode is checked and changed on the file itself
    /// rather than on whatever its path names by then. Not kept on Windows, where an open handle
    /// can make replacing the file fail.
    #[cfg(all(unix, feature = "generated-secrets"))]
    pub(crate) opened: OpenedFile,
}

/// The open file and its mode when it was read.
#[cfg(all(unix, feature = "generated-secrets"))]
pub(crate) struct OpenedFile {
    pub(crate) file: File,
    /// Its permission bits when it was read: what is reported if the file cannot be inspected
    /// again before its mode is changed.
    pub(crate) mode_when_read: u32,
}

/// What [`rewrite`] did.
pub(crate) struct Rewritten<A> {
    /// The configuration's content after the call (empty when there is no file).
    #[cfg_attr(
        not(feature = "generated-secrets"),
        expect(
            dead_code,
            reason = "only generated secrets load the content they wrote"
        )
    )]
    pub(crate) content: String,
    /// The file `content` was read from; `None` when this call wrote it or there is no file.
    #[cfg(all(unix, feature = "generated-secrets"))]
    pub(crate) opened: Option<OpenedFile>,
    /// What the change reported, when the file was written.
    pub(crate) applied: Option<A>,
    /// The backup of the previous content, when one was asked for and written.
    #[cfg_attr(
        not(feature = "config-migrations"),
        expect(dead_code, reason = "only migrations ask for a backup")
    )]
    pub(crate) backup: Option<PathBuf>,
    /// Why syncing the directory before using a file another start wrote failed, if it did.
    pub(crate) unsynced_directory: Option<std::io::ErrorKind>,
}

impl<A> Rewritten<A> {
    /// Nothing was written; `unsynced_directory` is the result of [`sync_before_use`], if it ran.
    fn unchanged(
        existing: Option<ConfigFile>,
        unsynced_directory: Option<std::io::ErrorKind>,
    ) -> Self {
        #[cfg(all(unix, feature = "generated-secrets"))]
        let (content, opened) = existing
            .map(|config| (config.content, config.opened))
            .unzip();
        #[cfg(not(all(unix, feature = "generated-secrets")))]
        let content = existing.map(|config| config.content);
        Self {
            content: content.unwrap_or_default(),
            #[cfg(all(unix, feature = "generated-secrets"))]
            opened,
            applied: None,
            backup: None,
            unsynced_directory,
        }
    }
}

/// The operator's line for a failed [`sync_before_use`], shared by both reports.
pub(crate) fn unsynced_directory_notice(file: &Path, kind: std::io::ErrorKind) -> String {
    format!(
        "could not sync the directory holding {} before using it ({kind}); it is used as it is",
        file.display()
    )
}

/// Test pause points of [`rewrite`], so tests can order concurrent starts deterministically.
/// Production passes no-ops.
#[derive(Default)]
pub(crate) struct Pauses<'a> {
    /// After the lock-free read found something to write, before the lock.
    pub(crate) before_lock: Option<Box<dyn FnOnce() + 'a>>,
    /// After the temporary file is written and synced, before it is renamed or linked into place.
    pub(crate) before_publish: Option<Box<dyn FnOnce() + 'a>>,
    /// After the file is in place, before the directory sync, while the lock is held.
    pub(crate) after_rename: Option<Box<dyn FnOnce() + 'a>>,
    /// After the directory sync, before the lock is released.
    pub(crate) after_sync: Option<Box<dyn FnOnce() + 'a>>,
    /// On the read path, when the shared lock was found held by a writer, before waiting for it.
    pub(crate) shared_lock_contended: Option<Box<dyn FnOnce() + 'a>>,
    /// Makes every directory sync fail, to test both failure policies.
    #[cfg(test)]
    pub(crate) fail_directory_sync: bool,
}

impl Pauses<'_> {
    fn run(pause: &mut Option<Box<dyn FnOnce() + '_>>) {
        if let Some(pause) = pause.take() {
            pause();
        }
    }
}

/// Applies `change` to the configuration at `path` when it is needed, under the rules of the
/// module documentation. With `backup`, the previous content is first written to
/// `<file>.bak-<UTC timestamp>` (private, synced, never overwritten), named from that clock.
///
/// When `change` is needed on a missing file, the file is created, with its missing directories.
pub(crate) fn rewrite<R: Rewrite>(
    path: &Path,
    change: &R,
    backup: Option<&dyn aster_forge_utils::time::TimeSource>,
    pauses: &mut Pauses<'_>,
) -> Result<Rewritten<R::Applied>, R::Error> {
    // Fast path without the exclusive lock: when nothing is to be written, a read-only mount, a
    // symlinked file or an unwritable directory is fine. Renames are atomic, so this read sees a
    // whole file.
    // A creation marker means a start is creating the file without hard links, or was
    // interrupted doing so: the file may be incomplete, so this start decides under the lock.
    let creating = exists(&creation_marker(path))?;
    let existing = read_config(path)?;
    if !creating && !change.needed(parse_existing(path, existing.as_ref())?.as_ref(), path)? {
        // Absent and nothing to write: nothing was ever written, so there is nothing to wait for
        // and no lock to resolve.
        if existing.is_none() {
            return Ok(Rewritten::unchanged(None, None));
        }
        // A writer may have renamed its file in but not yet synced the directory: then the change
        // is visible but not yet durable. A writer creates the lock file before it renames and
        // holds the lock until after the directory sync, and the lock file is never removed, so
        // if this read can see a written change, the lock file exists. Wait for any writer
        // through a shared lock, then read again. The lock file sits next to the resolved target,
        // so a symlinked or differently spelled path finds the writer's lock.
        let lock_path = lock_path(path)?;
        let lock = match File::open(&lock_path) {
            Ok(lock) => lock,
            // No writer has ever run: nothing is in flight.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Rewritten::unchanged(existing, None));
            }
            Err(source) => return Err(io_error("open lock", &lock_path, source).into()),
        };
        match lock.try_lock_shared() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                Pauses::run(&mut pauses.shared_lock_contended);
                lock.lock_shared()
                    .map_err(|source| io_error("lock", &lock_path, source))?;
            }
            Err(std::fs::TryLockError::Error(source)) => {
                return Err(io_error("lock", &lock_path, source).into());
            }
        }
        let existing = read_config(path)?;
        if !change.needed(parse_existing(path, existing.as_ref())?.as_ref(), path)? {
            let unsynced = sync_before_use(path, pauses);
            return Ok(Rewritten::unchanged(existing, unsynced));
        }
        // The file changed under us (another start removed what was written): write it again.
    }

    Pauses::run(&mut pauses.before_lock);
    create_directory(parent_dir(path), pauses)?;
    let lock_path = lock_path(path)?;
    let lock = match open_private(&lock_path, false) {
        Ok(lock) => lock,
        Err(source) => {
            let error = io_error("open lock", &lock_path, source);
            return Err(classify_lock_failure(path, change, error));
        }
    };
    lock.lock()
        .map_err(|source| io_error("lock", &lock_path, source))?;
    // No other writer runs now: a marker next to a file is an interrupted creation, and any
    // temporary file was left by an interrupted writer.
    refuse_interrupted_creation(path)?;
    remove_leftovers(path)?;

    // Under the lock: re-read, since another start may have written first. If it has, the
    // configuration is used as it is, even if it has become read-only or a link meanwhile; the
    // write preconditions apply only when this call must write. A file that appears while this
    // call creates one was made outside the lock: it is kept, and this call starts over with it,
    // once.
    for _ in 0..2 {
        let existing = read_config(path)?;
        let document = parse_existing(path, existing.as_ref())?;
        if !change.needed(document.as_ref(), path)? {
            let unsynced = sync_before_use(path, pauses);
            return Ok(Rewritten::unchanged(existing, unsynced));
        }
        check_writable(path)?;

        let (document, applied) = change.apply(document, path)?;
        let backup = match (backup, &existing) {
            (Some(clock), Some(previous)) => Some(write_backup(path, &previous.content, clock)?),
            _ => None,
        };
        let content = document.to_string();
        let publish = if existing.is_some() {
            Publish::Replace
        } else {
            Publish::CreateNew
        };
        match persist(path, &content, publish, pauses)? {
            Published::InPlace => {}
            Published::PathTaken => continue,
        }
        // Held until after the directory sync, so lock-free readers wait for a durable file (see
        // the fast path).
        drop(lock);
        return Ok(Rewritten {
            content,
            #[cfg(all(unix, feature = "generated-secrets"))]
            opened: None,
            applied: Some(applied),
            backup,
            unsynced_directory: None,
        });
    }
    // Something outside the lock created the file twice and removed it in between.
    Err(io_error("create", path, std::io::ErrorKind::AlreadyExists.into()).into())
}

/// The marker [`create_in_place`] keeps next to a file it is creating.
fn creation_marker(path: &Path) -> PathBuf {
    sidecar(path, ".creating")
}

fn exists(path: &Path) -> Result<bool, ConfigFileError> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(source) => Err(io_error("inspect", path, source)),
    }
}

/// Refuses a file that has a creation marker next to it: without the lock, a start may be
/// creating it; under the lock, one was interrupted doing so.
pub(crate) fn refuse_interrupted_creation(path: &Path) -> Result<(), ConfigFileError> {
    let marker = creation_marker(path);
    if exists(&marker)? && exists(path)? {
        return Err(ConfigFileError::Incomplete {
            path: path.to_path_buf(),
            marker,
        });
    }
    Ok(())
}

/// Removes what interrupted writers left next to `path`: temporary files (`<file>.tmp-*`) and a
/// creation marker without a file. Only a writer holding the lock creates them, and the caller
/// holds it, so none of them is in use.
fn remove_leftovers(path: &Path) -> Result<(), ConfigFileError> {
    let name = path.file_name().unwrap_or_default();
    let mut temporary = name.to_os_string();
    temporary.push(".tmp-");
    let marker = creation_marker(path);
    let directory = parent_dir(path);
    let entries =
        std::fs::read_dir(directory).map_err(|source| io_error("list", directory, source))?;
    for entry in entries {
        let entry = entry.map_err(|source| io_error("list", directory, source))?;
        let file_name = entry.file_name();
        let leftover = file_name
            .as_encoded_bytes()
            .starts_with(temporary.as_encoded_bytes())
            || Some(file_name.as_os_str()) == marker.file_name();
        if leftover && entry.file_type().is_ok_and(|kind| kind.is_file()) {
            let leftover = entry.path();
            std::fs::remove_file(&leftover)
                .map_err(|source| io_error("remove", &leftover, source))?;
        }
    }
    Ok(())
}

/// The lock file could not be opened (typically: the directory is not writable). If the
/// configuration itself would refuse the write, report that instead, so a read-only file is named
/// as such; a file completed by another start meanwhile is not refused here (the lock error
/// stands).
fn classify_lock_failure<R: Rewrite>(
    path: &Path,
    change: &R,
    lock_error: ConfigFileError,
) -> R::Error {
    let still_needed = read_config(path)
        .and_then(|existing| parse_existing(path, existing.as_ref()))
        .map(|document| change.needed(document.as_ref(), path));
    match still_needed {
        Ok(Ok(true)) => check_writable(path).err().unwrap_or(lock_error).into(),
        _ => lock_error.into(),
    }
}

/// The sidecar lock of the configuration's resolved target, so every spelling of the path
/// (relative, absolute, through a symlink or a symlinked directory) shares one lock. A missing
/// file resolves through its directory.
pub(crate) fn lock_path(path: &Path) -> Result<PathBuf, ConfigFileError> {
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

/// Before a start uses a configuration that another start may have written, syncs the directory
/// holding its resolved target: a writer that crashed between its rename and its directory sync
/// left the rename undurable. Unlike the writer's own sync, a failure here (for example on a
/// read-only mount, where no rename can be pending) is returned for the caller's report, and the
/// configuration is still used. Nothing is logged: this runs before logging is set up.
fn sync_before_use(path: &Path, pauses: &Pauses<'_>) -> Option<std::io::ErrorKind> {
    std::fs::canonicalize(path)
        .and_then(|resolved| sync_directory(parent_dir(&resolved), pauses))
        .err()
        .map(|error| error.kind())
}

/// Reads the configuration when it is a regular file (or a symlink to one); `None` when it does
/// not exist. Anything else is refused before it is opened: opening a FIFO would block startup.
pub(crate) fn read_config(path: &Path) -> Result<Option<ConfigFile>, ConfigFileError> {
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => read_open(path)
            .map(Some)
            .map_err(|source| io_error("read", path, source)),
        Ok(_) => Err(ConfigFileError::NotARegularFile {
            path: path.to_path_buf(),
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(io_error("inspect", path, source)),
    }
}

fn read_open(path: &Path) -> std::io::Result<ConfigFile> {
    let mut file = File::open(path)?;
    let mut content = String::new();
    file.read_to_string(&mut content)?;
    Ok(ConfigFile {
        content,
        #[cfg(all(unix, feature = "generated-secrets"))]
        opened: OpenedFile {
            mode_when_read: {
                use std::os::unix::fs::MetadataExt as _;
                file.metadata()?.mode() & 0o7777
            },
            file,
        },
    })
}

fn parse_existing(
    path: &Path,
    existing: Option<&ConfigFile>,
) -> Result<Option<DocumentMut>, ConfigFileError> {
    existing
        .map(|config| parse(path, &config.content))
        .transpose()
}

pub(crate) fn parse(path: &Path, content: &str) -> Result<DocumentMut, ConfigFileError> {
    content
        .parse::<DocumentMut>()
        .map_err(|error| ConfigFileError::InvalidToml {
            path: path.to_path_buf(),
            span: error.span(),
        })
}

/// The write preconditions: an existing configuration must be a regular file (not a symlink),
/// without other hard links, and not read-only.
fn check_writable(path: &Path) -> Result<(), ConfigFileError> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(source) => return Err(io_error("inspect", path, source)),
    };
    if !metadata.file_type().is_file() || hard_link_count(&metadata) > 1 {
        return Err(ConfigFileError::NotARegularFile {
            path: path.to_path_buf(),
        });
    }
    if metadata.permissions().readonly() {
        return Err(ConfigFileError::ReadOnly {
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

/// Windows exposes the link count only through an unstable std API, so other hard links are not
/// detected there: a documented, accepted limitation (no unsafe FFI to
/// `GetFileInformationByHandle`).
#[cfg(not(unix))]
fn hard_link_count(_metadata: &std::fs::Metadata) -> u64 {
    1
}

/// The table at `path_in_file`, if every table on the way exists. A non-table on the way is an
/// error.
pub(crate) fn table<'d>(
    document: &'d DocumentMut,
    path_in_file: &[&str],
    file: &Path,
) -> Result<Option<&'d dyn TableLike>, ConfigFileError> {
    let mut table: &dyn TableLike = document.as_table();
    for (depth, name) in path_in_file.iter().enumerate() {
        match table.get(name) {
            None => return Ok(None),
            Some(item) => {
                table = item
                    .as_table_like()
                    .ok_or_else(|| not_a_table(file, &path_in_file[..=depth]))?;
            }
        }
    }
    Ok(Some(table))
}

/// [`table`], mutable: the table at `path_in_file`, if every table on the way exists.
#[cfg(feature = "config-migrations")]
pub(crate) fn existing_table_mut<'d>(
    document: &'d mut DocumentMut,
    path_in_file: &[&str],
    file: &Path,
) -> Result<Option<&'d mut dyn TableLike>, ConfigFileError> {
    let mut table: &mut dyn TableLike = document.as_table_mut();
    for (depth, name) in path_in_file.iter().enumerate() {
        match table.get_mut(name) {
            None => return Ok(None),
            Some(item) => {
                table = item
                    .as_table_like_mut()
                    .ok_or_else(|| not_a_table(file, &path_in_file[..=depth]))?;
            }
        }
    }
    Ok(Some(table))
}

/// The table at `path_in_file`, created as standard tables where missing. Existing inline tables
/// (`auth = { ... }`) are used as they are.
pub(crate) fn table_mut<'d>(
    document: &'d mut DocumentMut,
    path_in_file: &[&str],
    file: &Path,
) -> Result<&'d mut dyn TableLike, ConfigFileError> {
    let mut table: &mut dyn TableLike = document.as_table_mut();
    for (depth, name) in path_in_file.iter().enumerate() {
        let item = table.entry(name).or_insert(Item::Table(Table::new()));
        table = item
            .as_table_like_mut()
            .ok_or_else(|| not_a_table(file, &path_in_file[..=depth]))?;
    }
    Ok(table)
}

fn not_a_table(file: &Path, path_in_file: &[&str]) -> ConfigFileError {
    ConfigFileError::NotATable {
        path: file.to_path_buf(),
        name: path_in_file.join("."),
    }
}

/// Writes `previous` to `<file>.bak-<UTC timestamp>`: private, synced, and never over an existing
/// file. The rename that follows syncs the directory, which makes the backup's name durable too.
fn write_backup(
    path: &Path,
    previous: &str,
    clock: &dyn aster_forge_utils::time::TimeSource,
) -> Result<PathBuf, ConfigFileError> {
    #[expect(
        clippy::disallowed_methods,
        reason = "exemption 5 of #404: a backup file name, never stored or compared, read before any database exists; config-migrations does not depend on aster_forge_db"
    )]
    let reading = clock.now();
    let backup = sidecar(path, &format!(".bak-{}", reading.format("%Y%m%dT%H%M%SZ")));
    let mut file =
        open_private(&backup, true).map_err(|source| io_error("create backup", &backup, source))?;
    file.write_all(previous.as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(|source| io_error("write backup", &backup, source))?;
    Ok(backup)
}

/// How [`persist`] puts the new file at its path.
#[derive(Clone, Copy)]
enum Publish {
    /// Renames it over the existing file.
    Replace,
    /// Links it in only where there is nothing, then removes the temporary name: a file someone
    /// created meanwhile, outside the lock, is never replaced.
    CreateNew,
}

/// What [`persist`] did.
enum Published {
    InPlace,
    /// [`Publish::CreateNew`] found something at the path; nothing was written there.
    PathTaken,
}

/// The one durable write-back: a private temporary file next to `path` (exactly `0600` on Unix,
/// whatever the umask), written and synced, put in place as `publish` says, then the directory
/// synced. Every write path goes through it.
///
/// A failure before the file is in place leaves `path` untouched and removes the temporary file.
/// A failed directory sync is [`ConfigFileError::DirectorySync`]: the file is in place but may not
/// survive a crash. On Windows there is no directory sync (std cannot open a directory there); the
/// file itself is still synced.
fn persist(
    path: &Path,
    content: &str,
    publish: Publish,
    pauses: &mut Pauses<'_>,
) -> Result<Published, ConfigFileError> {
    // A random name: unique across processes and calls, whatever the clock reads.
    let temporary = sidecar(
        path,
        &format!(
            ".tmp-{}-{}",
            std::process::id(),
            aster_forge_utils::id::new_uuid()
        ),
    );
    // A name clash fails here before anything is ours to clean up; only a file this call created
    // is removed on a later failure.
    let mut file =
        open_private(&temporary, true).map_err(|source| io_error("create", &temporary, source))?;
    let written = file
        .write_all(content.as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(|source| io_error("write", &temporary, source));
    if let Err(error) = written {
        let _ = std::fs::remove_file(&temporary);
        return Err(error);
    }
    Pauses::run(&mut pauses.before_publish);
    let published = match publish {
        Publish::Replace => std::fs::rename(&temporary, path)
            .map(|()| Published::InPlace)
            .map_err(|source| io_error("replace", path, source)),
        Publish::CreateNew => match std::fs::hard_link(&temporary, path) {
            // The file is in place either way; a temporary name that could not be removed is
            // removed by the next write (`remove_leftovers`).
            Ok(()) => Ok(Published::InPlace),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                Ok(Published::PathTaken)
            }
            // No hard links here (or the link failed otherwise): create the file in place.
            Err(_) => {
                let _ = std::fs::remove_file(&temporary);
                create_in_place(path, content, pauses)
            }
        },
    };
    if matches!(publish, Publish::CreateNew) {
        let _ = std::fs::remove_file(&temporary);
    }
    match published {
        Ok(Published::InPlace) => {}
        Ok(Published::PathTaken) => {
            let _ = std::fs::remove_file(&temporary);
            return Ok(Published::PathTaken);
        }
        Err(error) => {
            let _ = std::fs::remove_file(&temporary);
            return Err(error);
        }
    }
    Pauses::run(&mut pauses.after_rename);
    let directory = parent_dir(path);
    sync_directory(directory, pauses).map_err(|source| ConfigFileError::DirectorySync {
        directory: directory.to_path_buf(),
        source,
    })?;
    Pauses::run(&mut pauses.after_sync);
    Ok(Published::InPlace)
}

/// Creates the file at `path` where hard links are unavailable: only if nothing is there, with a
/// creation marker next to it until the file is complete and synced, so a crash in between is
/// refused at the next start ([`refuse_interrupted_creation`]) instead of loading part of it. The
/// marker's removal is made durable by the caller's directory sync.
fn create_in_place(
    path: &Path,
    content: &str,
    pauses: &Pauses<'_>,
) -> Result<Published, ConfigFileError> {
    let marker = creation_marker(path);
    let directory = parent_dir(path);
    open_private(&marker, true).map_err(|source| io_error("create", &marker, source))?;
    let sync = || {
        sync_directory(directory, pauses).map_err(|source| ConfigFileError::DirectorySync {
            directory: directory.to_path_buf(),
            source,
        })
    };
    sync()?;
    let remove_marker =
        || std::fs::remove_file(&marker).map_err(|source| io_error("remove", &marker, source));
    let mut file = match open_private(path, true) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            remove_marker()?;
            sync()?;
            return Ok(Published::PathTaken);
        }
        Err(source) => {
            remove_marker()?;
            return Err(io_error("create", path, source));
        }
    };
    if let Err(source) = file
        .write_all(content.as_bytes())
        .and_then(|()| file.sync_all())
    {
        // This call created the file, so the partial one is removed.
        let _ = std::fs::remove_file(path);
        remove_marker()?;
        return Err(io_error("write", path, source));
    }
    // Until this sync, a crash may lose the file but keep the marker, which then reads as
    // nothing created.
    sync()?;
    remove_marker()?;
    Ok(Published::InPlace)
}

/// Creates `directory` and its missing ancestors, then syncs each new one's parent, so a crash
/// cannot lose the directory together with the configuration written into it. Concurrent starts
/// may both create it.
fn create_directory(directory: &Path, pauses: &Pauses<'_>) -> Result<(), ConfigFileError> {
    let missing: Vec<&Path> = directory
        .ancestors()
        .take_while(|ancestor| !ancestor.as_os_str().is_empty() && !ancestor.exists())
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    std::fs::create_dir_all(directory)
        .map_err(|source| io_error("create directory", directory, source))?;
    for created in missing {
        let parent = parent_dir(created);
        sync_directory(parent, pauses)
            .map_err(|source| io_error("sync directory", parent, source))?;
    }
    Ok(())
}

/// Syncs a directory, making a rename in it durable. A no-op on Windows.
#[cfg_attr(
    all(not(unix), not(test)),
    expect(
        clippy::unnecessary_wraps,
        reason = "one signature for every platform; only the Unix sync can fail"
    )
)]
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

/// The directory holding `path`; a bare file name lives in the current directory (its `parent()`
/// is empty).
pub(crate) fn parent_dir(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

/// Opens a private file for reading and writing: a new one (`create_new`) or an existing or new
/// one. On Unix it is set to exactly `0600` through the handle before anything is written, so a
/// restrictive umask can neither widen nor narrow it (a file the owner cannot read would fail the
/// next start). On Windows the file inherits the directory's ACL.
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

fn io_error(operation: &'static str, path: &Path, source: std::io::Error) -> ConfigFileError {
    ConfigFileError::Io {
        operation,
        path: path.to_path_buf(),
        source,
    }
}
