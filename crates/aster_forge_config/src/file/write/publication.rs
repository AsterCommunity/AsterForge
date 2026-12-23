//! Private file creation, backup, atomic publication and cleanup under the writer's lock.

use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};

use super::{ConfigFileError, RewriteHooks, io_error, parent_dir, sidecar};

/// Removes the temporary files interrupted writers left next to `path`, named as [`persist`]
/// names them (`<file>.tmp-<pid>-<uuid>`). Only a writer holding the lock creates them, and the
/// caller holds it, so none of them is in use. Best effort: a leftover that cannot be removed
/// only matters if it is a second name of the file, which the write's own check refuses.
pub(super) fn remove_leftovers(path: &Path) {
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

/// Writes `previous` to `<file>.bak-<UTC timestamp>`: private, synced, and never over an existing
/// file. A second write in the same second takes `<file>.bak-<UTC timestamp>-1`, `-2`, ... so
/// two migrations in one second never collide. The rename that follows syncs the directory,
/// which makes the backup's name durable too.
pub(super) fn write_backup(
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
pub(super) enum Publish {
    /// Renames it over the existing file.
    Replace,
    /// Puts it in place only where there is nothing (see [`publish_new`]): a file someone created
    /// meanwhile, outside the lock, is never replaced.
    CreateNew,
}

/// What [`persist`] did.
pub(super) enum Published {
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
pub(super) fn persist(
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

/// How [`open_private`] opens its file.
#[derive(Clone, Copy)]
pub(super) enum PrivateOpen {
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
pub(super) fn open_private(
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
