//! The one write path for the product's `config.toml`.
//!
//! `generated_secrets` (feature `generated-secrets`) and `migrations` (feature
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
//!   whatever the umask. Each file Forge creates or writes (the temporary file that becomes the
//!   configuration, the lock, a backup) is checked right after: where the filesystem ignores the
//!   mode (FAT or exFAT mounted without a private mask), the write is refused with
//!   [`ConfigFileError::NotPrivate`] before anything is written to it, never left readable by
//!   others. On Windows the file inherits the directory's ACL; restrict the directory
//!   instead. Windows has no directory sync (std cannot open a directory there); the file itself
//!   is still synced.
//! - When nothing is written the file is only read: no lock file is created, and read-only
//!   mounts, symlinks and unwritable directories are fine. The same holds when another start
//!   completed the file while this one waited for the lock.
//! - What a missing file means is the change's decision: migrations have nothing to do,
//!   generated secrets create it from the product's template. Missing directories on its path are
//!   then created too, with the process's default permissions, and (on Unix) synced into their
//!   parents. A new file is published in a way that never replaces anything: if something
//!   outside Forge (a deployment script, an older binary) created the file meanwhile, that file
//!   stays and the change is applied to it instead (once; a second such file fails the call). The
//!   publication is a no-replace rename (Linux `renameat2(RENAME_NOREPLACE)`, macOS
//!   `renamex_np(RENAME_EXCL)`, Windows `MoveFileExW` without `MOVEFILE_REPLACE_EXISTING`), and a
//!   hard link where the filesystem refuses that rename with `EINVAL` or the kernel lacks it
//!   (on Linux: NFS, FUSE without `rename2`; macOS reports an unsupported flag as `ENOTSUP`, which
//!   is not retried) or on other Unix systems; it is atomic either way, so a reader without
//!   the lock sees no file or the whole file. Where the filesystem has neither (exFAT on macOS;
//!   possibly some FUSE and SMB mounts), a new file is refused with
//!   [`ConfigFileError::CreateUnsupported`] rather than written over whatever might appear.
//! - A writer removes, best effort, the temporary files an interrupted writer left
//!   (`<file>.tmp-<pid>-<uuid>`, nothing else), under the lock and before it checks the file, so
//!   a file a crash left with a second name is writable again.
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
//!   would also refuse the write (read-only, a link, a change that refuses the re-read file), the
//!   configuration's or change's error is reported, not the lock's.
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
    /// The configuration is missing, and a new file could not be put in place: that is done only
    /// with a no-replace rename (or a hard link where the rename is unsupported), which never
    /// replaces a file created meanwhile, and it failed. The source says why; a filesystem that
    /// supports neither (exFAT on macOS) fails this way on every start. Create the file from the
    /// product's default configuration, or keep it on another filesystem.
    #[error(
        "{} is missing, and a new file could not be put in place without the risk of replacing \
         one (a no-replace rename, or a hard link where that is unsupported, failed): if its \
         filesystem supports neither, create it from the product's default configuration, or \
         keep it on another filesystem",
        path.display()
    )]
    CreateUnsupported {
        /// The configuration file.
        path: PathBuf,
        /// The filesystem's refusal.
        #[source]
        source: std::io::Error,
    },
    /// A file Forge creates or writes (the new configuration, its lock or a backup) still gives
    /// its group or other users access after Forge set its mode to `0600`: its filesystem ignores
    /// the mode (FAT or exFAT mounted without a private mask, bind mounts that drop modes).
    /// Nothing was written to it. Mount it with options that keep modes private (`fmask=0077` or
    /// `umask=0077` for FAT), or keep the configuration on a filesystem that keeps permissions.
    #[error(
        "{} keeps mode {mode:04o} after it was set to 0600: its filesystem ignores file modes, so \
         the configuration's secrets would be readable by others; mount it with options that \
         keep modes private (fmask=0077 or umask=0077 for FAT), or keep the configuration on a \
         filesystem that keeps permissions",
        path.display()
    )]
    NotPrivate {
        /// The file whose mode did not take.
        path: PathBuf,
        /// Its permission bits after the change, such as `0o755`.
        mode: u32,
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

/// The operator's note for a failed [`sync_before_use`], shared by both helpers.
pub(crate) fn unsynced_directory_notice(file: &Path, kind: std::io::ErrorKind) -> String {
    format!(
        "could not sync the directory holding {} before using it ({kind}); it is used as it is",
        file.display()
    )
}

/// The points of [`rewrite`] where its caller may act, each a no-op by default: production
/// passes [`NoHooks`]. Tests order concurrent starts through them and inject a directory sync
/// failure, without a test-only field or branch in the write path (#613).
pub(crate) trait RewriteHooks {
    /// On the read path, when the shared lock was found held by a writer, before waiting for it.
    fn shared_lock_contended(&mut self) {}

    /// After the lock-free read found something to write, before the lock.
    fn before_lock(&mut self) {}

    /// After the temporary file is written and synced, before it is renamed or linked into place.
    fn before_publish(&mut self) {}

    /// After a new file found its path taken by a file created outside the lock, before the path
    /// is read again.
    fn path_taken(&mut self) {}

    /// After the file is in place, before the directory sync, while the lock is held.
    fn after_rename(&mut self) {}

    /// After the directory sync, before the lock is released.
    fn after_sync(&mut self) {}

    /// Syncs `directory`, making a rename in it durable.
    fn sync_directory(&self, directory: &Path) -> std::io::Result<()> {
        sync_directory(directory)
    }

    /// The permission bits of `file` (at `path`), which Forge has just set to `0600`.
    #[cfg(unix)]
    fn file_mode(&self, _path: &Path, file: &File) -> std::io::Result<u32> {
        use std::os::unix::fs::MetadataExt as _;
        Ok(file.metadata()?.mode() & 0o7777)
    }
}

/// The hooks of a production [`rewrite`]: none.
pub(crate) struct NoHooks;

impl RewriteHooks for NoHooks {}

/// Applies `change` to the configuration at `path` when it is needed, under the rules of the
/// module documentation. With `backup`, the previous content is first written to
/// `<file>.bak-<UTC timestamp>` (private, synced, never overwritten, `-N` suffix on a same-second
/// collision), named from that clock.
///
/// When `change` is needed on a missing file, the file is created, with its missing directories.
pub(crate) fn rewrite<R: Rewrite>(
    path: &Path,
    change: &R,
    backup: Option<&dyn aster_forge_utils::time::TimeSource>,
    hooks: &mut dyn RewriteHooks,
) -> Result<Rewritten<R::Applied>, R::Error> {
    // Fast path without the exclusive lock: when nothing is to be written, a read-only mount, a
    // symlinked file or an unwritable directory is fine. Renames are atomic, so this read sees a
    // whole file.
    let existing = read_config(path)?;
    if !change.needed(parse_existing(path, existing.as_ref())?.as_ref(), path)? {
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
                hooks.shared_lock_contended();
                lock.lock_shared()
                    .map_err(|source| io_error("lock", &lock_path, source))?;
            }
            Err(std::fs::TryLockError::Error(source)) => {
                return Err(io_error("lock", &lock_path, source).into());
            }
        }
        let existing = read_config(path)?;
        if !change.needed(parse_existing(path, existing.as_ref())?.as_ref(), path)? {
            let unsynced = sync_before_use(path, hooks);
            return Ok(Rewritten::unchanged(existing, unsynced));
        }
        // The file changed under us (another start removed what was written): write it again.
    }

    hooks.before_lock();
    create_directory(parent_dir(path), hooks)?;
    let lock_path = lock_path(path)?;
    let lock = open_private(&lock_path, PrivateOpen::CreateOrOpen, "open lock", hooks)
        .map_err(|error| classify_lock_failure(path, change, error))?;
    lock.lock()
        .map_err(|source| io_error("lock", &lock_path, source))?;
    // No other writer runs now: any temporary file was left by an interrupted writer.
    remove_leftovers(path);

    // Under the lock: re-read, since another start may have written first. If it has, the
    // configuration is used as it is, even if it has become read-only or a link meanwhile; the
    // write preconditions apply only when this call must write. A file that appears while this
    // call creates one was made outside the lock: it is kept, and this call starts over with it,
    // once.
    for _ in 0..2 {
        let existing = read_config(path)?;
        let document = parse_existing(path, existing.as_ref())?;
        if !change.needed(document.as_ref(), path)? {
            let unsynced = sync_before_use(path, hooks);
            return Ok(Rewritten::unchanged(existing, unsynced));
        }
        check_writable(path)?;

        let (document, applied) = change.apply(document, path)?;
        let backup = match (backup, &existing) {
            (Some(clock), Some(previous)) => {
                Some(write_backup(path, &previous.content, clock, hooks)?)
            }
            _ => None,
        };
        let content = document.to_string();
        let publish = if existing.is_some() {
            Publish::Replace
        } else {
            Publish::CreateNew
        };
        match persist(path, &content, publish, hooks)? {
            Published::InPlace => {}
            Published::PathTaken => {
                hooks.path_taken();
                continue;
            }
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

/// Removes the temporary files interrupted writers left next to `path`, named as [`persist`]
/// names them (`<file>.tmp-<pid>-<uuid>`). Only a writer holding the lock creates them, and the
/// caller holds it, so none of them is in use. Best effort: a leftover that cannot be removed
/// only matters if it is a second name of the file, which the write's own check refuses.
fn remove_leftovers(path: &Path) {
    let mut prefix = path.file_name().unwrap_or_default().to_os_string();
    prefix.push(".tmp-");
    let Ok(entries) = std::fs::read_dir(parent_dir(path)) else {
        return;
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let leftover = file_name
            .as_encoded_bytes()
            .strip_prefix(prefix.as_encoded_bytes())
            .is_some_and(is_temporary_suffix);
        if leftover && entry.file_type().is_ok_and(|kind| kind.is_file()) {
            remove_temporary(&entry.path());
        }
    }
}

/// Removes a temporary file, best effort: one that stays is removed by the next write
/// ([`remove_leftovers`]). A failure is logged at DEBUG with the file's name, never its content.
fn remove_temporary(temporary: &Path) {
    if let Err(error) = std::fs::remove_file(temporary) {
        aster_forge_logging::debug!(
            file = ?temporary.file_name(),
            error = &error as &dyn std::error::Error,
            "could not remove a temporary config file; the next write removes it"
        );
    }
}

/// Whether `suffix` is `<pid>-<uuid>`, as [`persist`] names its temporary files: decimal digits,
/// a hyphen, and a hyphenated UUID.
fn is_temporary_suffix(suffix: &[u8]) -> bool {
    let mut parts = suffix.splitn(2, |&byte| byte == b'-');
    let (Some(pid), Some(uuid)) = (parts.next(), parts.next()) else {
        return false;
    };
    !pid.is_empty()
        && pid.iter().all(u8::is_ascii_digit)
        && uuid.len() == 36
        && uuid.iter().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => *byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
}

/// The lock file could not be opened (typically: the directory is not writable). If the
/// configuration itself would refuse the write, report that instead, so a read-only file is named
/// as such, the change's own refusal of the re-read file (such as a key path the change needs as a
/// table) is returned rather than swallowed, and a file completed by another start meanwhile or a
/// re-read that fails keeps the lock error.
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
        Ok(Err(error)) => error,
        Ok(Ok(false)) | Err(_) => lock_error.into(),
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
/// read-only mount, where no rename can be pending) is returned for the caller to note, and the
/// configuration is still used. Nothing is logged: this runs before logging is set up.
fn sync_before_use(path: &Path, hooks: &dyn RewriteHooks) -> Option<std::io::ErrorKind> {
    std::fs::canonicalize(path)
        .and_then(|resolved| hooks.sync_directory(parent_dir(&resolved)))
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
                    .ok_or_else(|| not_a_table(file, path_in_file, depth))?;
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
                    .ok_or_else(|| not_a_table(file, path_in_file, depth))?;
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
            .ok_or_else(|| not_a_table(file, path_in_file, depth))?;
    }
    Ok(table)
}

/// `path` up to and including `path[depth]`, joined with dots: the name of a table on the way.
pub(crate) fn dotted_prefix(path: &[&str], depth: usize) -> String {
    path.split_at_checked(depth.saturating_add(1))
        .map_or(path, |(walked, _)| walked)
        .join(".")
}

/// The error for the item at `path_in_file[depth]`, which is not a table.
fn not_a_table(file: &Path, path_in_file: &[&str], depth: usize) -> ConfigFileError {
    ConfigFileError::NotATable {
        path: file.to_path_buf(),
        name: dotted_prefix(path_in_file, depth),
    }
}

/// Writes `previous` to `<file>.bak-<UTC timestamp>`: private, synced, and never over an existing
/// file. A second write in the same second takes `<file>.bak-<UTC timestamp>-1`, `-2`, ... so
/// two migrations in one second never collide. The rename that follows syncs the directory,
/// which makes the backup's name durable too.
fn write_backup(
    path: &Path,
    previous: &str,
    clock: &dyn aster_forge_utils::time::TimeSource,
    hooks: &dyn RewriteHooks,
) -> Result<PathBuf, ConfigFileError> {
    #[expect(
        clippy::disallowed_methods,
        reason = "exemption 5 of #404: a backup file name, never stored or compared, read before any database exists; config-migrations does not depend on aster_forge_db"
    )]
    let reading = clock.now();
    let stamp = reading.format("%Y%m%dT%H%M%SZ").to_string();
    for attempt in 0..1_000_u32 {
        let suffix = if attempt == 0 {
            format!(".bak-{stamp}")
        } else {
            format!(".bak-{stamp}-{attempt}")
        };
        let backup = sidecar(path, &suffix);
        let mut file = match open_private(&backup, PrivateOpen::CreateNew, "create backup", hooks) {
            Ok(file) => file,
            Err(error) => {
                let already_exists = matches!(
                    &error,
                    ConfigFileError::Io { source, .. }
                        if source.kind() == std::io::ErrorKind::AlreadyExists
                );
                if already_exists {
                    continue;
                }
                return Err(error);
            }
        };
        let written = file
            .write_all(previous.as_bytes())
            .and_then(|()| file.sync_all());
        if let Err(source) = written {
            remove_temporary(&backup);
            return Err(io_error("write backup", &backup, source));
        }
        return Ok(backup);
    }
    Err(io_error(
        "create backup",
        path,
        std::io::Error::from(std::io::ErrorKind::AlreadyExists),
    ))
}

/// How [`persist`] puts the new file at its path.
#[derive(Clone, Copy)]
enum Publish {
    /// Renames it over the existing file.
    Replace,
    /// Puts it in place only where there is nothing (see [`publish_new`]): a file someone created
    /// meanwhile, outside the lock, is never replaced.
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
    hooks: &mut dyn RewriteHooks,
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
    // A name clash fails here before anything is ours to clean up; a file this call created is
    // removed on a later failure (by `open_private` itself when it cannot be made private).
    let mut file = open_private(&temporary, PrivateOpen::CreateNew, "create", hooks)?;
    let written = file
        .write_all(content.as_bytes())
        .and_then(|()| file.sync_all());
    if let Err(source) = written {
        remove_temporary(&temporary);
        return Err(io_error("write", &temporary, source));
    }
    // Written and synced: closed before it moves, so no open handle can stand in the rename's way
    // (Windows).
    drop(file);
    hooks.before_publish();
    let published = match publish {
        Publish::Replace => std::fs::rename(&temporary, path)
            .map(|()| Published::InPlace)
            .map_err(|source| {
                remove_temporary(&temporary);
                io_error("replace", path, source)
            }),
        Publish::CreateNew => publish_new(&temporary, path),
    };
    if let Published::PathTaken = published? {
        return Ok(Published::PathTaken);
    }
    hooks.after_rename();
    let directory = parent_dir(path);
    hooks
        .sync_directory(directory)
        .map_err(|source| ConfigFileError::DirectorySync {
            directory: directory.to_path_buf(),
            source,
        })?;
    hooks.after_sync();
    Ok(Published::InPlace)
}

/// Moves `temporary` to `path` only where nothing is (#497), with tempfile's no-replace rename:
/// `renameat2(RENAME_NOREPLACE)` on Linux and `renamex_np(RENAME_EXCL)` on macOS, falling back
/// to a hard link and unlinking the temporary name only when the filesystem refuses the flag with
/// `EINVAL` or the kernel lacks the call (`ENOSYS`; macOS's `ENOTSUP` is not retried); `MoveFileExW` without `MOVEFILE_REPLACE_EXISTING` on
/// Windows; a hard link elsewhere. Each fails on an existing name, which is
/// [`Published::PathTaken`]; any other failure is [`ConfigFileError::CreateUnsupported`], and
/// the temporary file is removed. A temporary name the hard link fallback could not unlink is
/// removed by the next write ([`remove_leftovers`]).
fn publish_new(temporary: &Path, path: &Path) -> Result<Published, ConfigFileError> {
    // A relative name is made absolute, which fails only without a current directory.
    let owned = tempfile::TempPath::try_from_path(temporary).map_err(|source| {
        remove_temporary(temporary);
        io_error("resolve", temporary, source)
    })?;
    // On a failure, dropping `failed.path` removes the temporary file.
    match owned.persist_noclobber(path) {
        Ok(()) => Ok(Published::InPlace),
        Err(failed) if failed.error.kind() == std::io::ErrorKind::AlreadyExists => {
            Ok(Published::PathTaken)
        }
        Err(failed) => Err(ConfigFileError::CreateUnsupported {
            path: path.to_path_buf(),
            source: failed.error,
        }),
    }
}

/// Creates `directory` and its missing ancestors, then syncs each new one's parent, so a crash
/// cannot lose the directory together with the configuration written into it. Concurrent starts
/// may both create it.
fn create_directory(directory: &Path, hooks: &dyn RewriteHooks) -> Result<(), ConfigFileError> {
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
        hooks
            .sync_directory(parent)
            .map_err(|source| io_error("sync directory", parent, source))?;
    }
    Ok(())
}

/// Syncs a directory, making a rename in it durable. A no-op on Windows.
#[cfg_attr(
    not(unix),
    expect(
        clippy::unnecessary_wraps,
        reason = "one signature for every platform; only the Unix sync can fail"
    )
)]
fn sync_directory(directory: &Path) -> std::io::Result<()> {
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

/// How [`open_private`] opens its file.
#[derive(Clone, Copy)]
enum PrivateOpen {
    /// A new file; an existing one is an error.
    CreateNew,
    /// An existing file, or a new one.
    CreateOrOpen,
}

/// Opens a private file for reading and writing: a new one ([`PrivateOpen::CreateNew`]) or an
/// existing or new one (the lock). On Unix it is set to exactly `0600` through the handle before
/// anything is written, so a restrictive umask can neither widen nor narrow it (a file the owner
/// cannot read would fail the next start), and its mode is read back: where the filesystem
/// ignores it, the file is refused with [`ConfigFileError::NotPrivate`] (#497). A new file is
/// removed when it cannot be made private. On Windows the file inherits the directory's ACL.
/// Failing to open is [`ConfigFileError::Io`] with `operation`.
fn open_private(
    path: &Path,
    open: PrivateOpen,
    operation: &'static str,
    hooks: &dyn RewriteHooks,
) -> Result<File, ConfigFileError> {
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    match open {
        PrivateOpen::CreateNew => {
            options.create_new(true);
        }
        PrivateOpen::CreateOrOpen => {
            options.create(true).truncate(false);
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let file = options
        .open(path)
        .map_err(|source| io_error(operation, path, source))?;
    if let Err(error) = make_private(path, &file, hooks) {
        if matches!(open, PrivateOpen::CreateNew) {
            remove_temporary(path);
        }
        return Err(error);
    }
    Ok(file)
}

/// Sets `file` to exactly `0600` and refuses it ([`ConfigFileError::NotPrivate`]) when its mode
/// still gives its group or other users access: its filesystem ignores the mode.
#[cfg(unix)]
fn make_private(path: &Path, file: &File, hooks: &dyn RewriteHooks) -> Result<(), ConfigFileError> {
    use std::os::unix::fs::PermissionsExt as _;
    const GROUP_AND_OTHERS: u32 = 0o077;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))
        .map_err(|source| io_error("set the mode of", path, source))?;
    let mode = hooks
        .file_mode(path, file)
        .map_err(|source| io_error("inspect", path, source))?;
    if mode & GROUP_AND_OTHERS == 0 {
        return Ok(());
    }
    Err(ConfigFileError::NotPrivate {
        path: path.to_path_buf(),
        mode,
    })
}

/// Windows: the file has its directory's ACL; nothing is set or checked.
#[cfg(not(unix))]
#[expect(
    clippy::unnecessary_wraps,
    reason = "one signature for every platform; only the Unix change can fail"
)]
fn make_private(
    _path: &Path,
    _file: &File,
    _hooks: &dyn RewriteHooks,
) -> Result<(), ConfigFileError> {
    Ok(())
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
