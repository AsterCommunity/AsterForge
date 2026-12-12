//! Native `fuser` mapping for read-only, writable, and durable-create Linux engines.

use std::{ffi::OsStr, io, path::Path, time::Duration};

use aster_forge_cloud_files_core::CloudFilesBackend;
use fuser::{
    Config, Errno, FileAttr, FileType, Generation, INodeNo, MountOption, OpenAccMode, Owner,
    ReplyEntry,
};

use crate::{
    LinuxDispatchRejection, LinuxErrorCode, LinuxFileAccess, LinuxFileAttributes, LinuxInode,
    LinuxInvalidation, LinuxMountConfig, LinuxNode, LinuxNodeKind, LinuxWritebackStore, Result,
};

mod read_only;
mod writable;

pub use read_only::LinuxReadOnlyFilesystem;
pub use writable::LinuxWritableFilesystem;

/// Native kernel-cache invalidation port owned by one mounted FUSE session.
#[derive(Debug, Clone)]
pub struct LinuxKernelNotifier {
    inner: fuser::Notifier,
}

impl LinuxKernelNotifier {
    fn new(inner: fuser::Notifier) -> Self {
        Self { inner }
    }

    /// Applies one engine-produced invalidation to the mounted kernel namespace.
    ///
    /// # Errors
    ///
    /// Returns an error when the kernel rejects the invalidation or the mounted session is no
    /// longer available.
    pub fn apply(&self, invalidation: &LinuxInvalidation) -> io::Result<()> {
        match invalidation {
            LinuxInvalidation::Entry { parent, name } => self
                .inner
                .inval_entry(INodeNo(parent.get()), OsStr::new(name)),
            LinuxInvalidation::Inode { inode } => {
                self.inner.inval_inode(INodeNo(inode.get()), 0, 0)
            }
            LinuxInvalidation::Delete {
                parent,
                child,
                name,
            } => self.inner.delete(
                INodeNo(parent.get()),
                INodeNo(child.get()),
                OsStr::new(name),
            ),
        }
    }

    /// Applies an ordered engine plan, stopping at the first kernel error.
    ///
    /// # Errors
    ///
    /// Returns the first error produced while applying an invalidation to the kernel.
    pub fn apply_all<'a>(
        &self,
        invalidations: impl IntoIterator<Item = &'a LinuxInvalidation>,
    ) -> io::Result<()> {
        for invalidation in invalidations {
            self.apply(invalidation)?;
        }
        Ok(())
    }
}

/// Background FUSE session that exposes notifier and explicit join/unmount boundaries.
#[derive(Debug)]
pub struct LinuxBackgroundSession {
    inner: fuser::BackgroundSession,
}

impl LinuxBackgroundSession {
    /// Returns a cloneable kernel notification port for remote-change workers.
    #[must_use]
    pub fn notifier(&self) -> LinuxKernelNotifier {
        LinuxKernelNotifier::new(self.inner.notifier())
    }

    /// Waits for the mounted session thread to finish.
    ///
    /// # Errors
    ///
    /// Returns an error when the background session thread terminates with an I/O failure.
    pub fn join(self) -> io::Result<()> {
        self.inner.join()
    }

    /// Unmounts the filesystem and then joins its session thread.
    ///
    /// # Errors
    ///
    /// Returns an error when unmounting or joining the background session fails.
    pub fn unmount_and_join(self) -> io::Result<()> {
        self.inner.umount_and_join()
    }
}

fn errno(code: LinuxErrorCode) -> Errno {
    match code {
        LinuxErrorCode::NotFound => Errno::ENOENT,
        LinuxErrorCode::AlreadyExists => Errno::EEXIST,
        LinuxErrorCode::DirectoryNotEmpty => Errno::ENOTEMPTY,
        LinuxErrorCode::IsDirectory => Errno::EISDIR,
        LinuxErrorCode::NotDirectory => Errno::ENOTDIR,
        LinuxErrorCode::AccessDenied => Errno::EACCES,
        LinuxErrorCode::ReadOnlyFilesystem => Errno::EROFS,
        LinuxErrorCode::TryAgain => Errno::EAGAIN,
        LinuxErrorCode::Stale => Errno::ESTALE,
        LinuxErrorCode::NotSupported => Errno::ENOSYS,
        LinuxErrorCode::InvalidArgument => Errno::EINVAL,
        LinuxErrorCode::Io => Errno::EIO,
    }
}

fn file_access(mode: OpenAccMode) -> LinuxFileAccess {
    match mode {
        OpenAccMode::O_RDONLY => LinuxFileAccess::Read,
        OpenAccMode::O_WRONLY => LinuxFileAccess::Write,
        OpenAccMode::O_RDWR => LinuxFileAccess::ReadWrite,
    }
}

fn request_inode(inode: INodeNo) -> Result<LinuxInode> {
    LinuxInode::new(u64::from(inode))
}

fn file_type(kind: LinuxNodeKind) -> FileType {
    match kind {
        LinuxNodeKind::File => FileType::RegularFile,
        LinuxNodeKind::Directory => FileType::Directory,
    }
}

fn file_attr(attributes: &LinuxFileAttributes) -> FileAttr {
    FileAttr {
        ino: INodeNo(attributes.inode().get()),
        size: attributes.size(),
        blocks: attributes.blocks(),
        atime: attributes.time(),
        mtime: attributes.time(),
        ctime: attributes.time(),
        crtime: attributes.time(),
        kind: file_type(attributes.kind()),
        perm: attributes.permissions(),
        nlink: attributes.links(),
        uid: attributes.uid(),
        gid: attributes.gid(),
        rdev: 0,
        blksize: attributes.block_size(),
        flags: 0,
    }
}

fn reply_entry(reply: ReplyEntry, ttl: Duration, node: &LinuxNode) {
    reply.entry(
        &ttl,
        &file_attr(node.attributes()),
        Generation(node.generation().get()),
    );
}

fn rejection_errno(rejection: LinuxDispatchRejection) -> Errno {
    errno(rejection.error_code())
}

/// Mounts a blocking read-only FUSE session using product-neutral hardened defaults.
///
/// # Errors
///
/// Returns an error when the mountpoint cannot be opened or the FUSE session cannot be mounted.
pub fn mount_read_only<B>(
    filesystem: LinuxReadOnlyFilesystem<B>,
    mountpoint: impl AsRef<Path>,
    config: &LinuxMountConfig,
) -> io::Result<()>
where
    B: CloudFilesBackend + 'static,
{
    let mut options = Config::default();
    options.n_threads = config.kernel_threads();
    options.clone_fd = config.fuse_device() == crate::LinuxFuseDevice::ClonedPerWorker;
    options.mount_options.extend([
        MountOption::RO,
        MountOption::DefaultPermissions,
        MountOption::NoDev,
        MountOption::NoSuid,
        MountOption::NoExec,
        MountOption::FSName(config.filesystem_name().to_owned()),
    ]);
    if let Some(subtype) = config.subtype() {
        options
            .mount_options
            .push(MountOption::Subtype(subtype.to_owned()));
    }
    fuser::mount(filesystem, mountpoint, &options)
}

/// Spawns a read-only FUSE session and returns its kernel invalidation lifecycle handle.
///
/// # Errors
///
/// Returns an error when the mountpoint cannot be opened or the background FUSE session cannot be
/// started.
pub fn spawn_mount_read_only<B>(
    filesystem: LinuxReadOnlyFilesystem<B>,
    mountpoint: impl AsRef<Path>,
    config: &LinuxMountConfig,
) -> io::Result<LinuxBackgroundSession>
where
    B: CloudFilesBackend + 'static,
{
    let mut options = Config::default();
    options.n_threads = config.kernel_threads();
    options.clone_fd = config.fuse_device() == crate::LinuxFuseDevice::ClonedPerWorker;
    options.mount_options.extend([
        MountOption::RO,
        MountOption::DefaultPermissions,
        MountOption::NoDev,
        MountOption::NoSuid,
        MountOption::NoExec,
        MountOption::FSName(config.filesystem_name().to_owned()),
    ]);
    if let Some(subtype) = config.subtype() {
        options
            .mount_options
            .push(MountOption::Subtype(subtype.to_owned()));
    }
    fuser::spawn_mount(filesystem, mountpoint, &options)
        .map(|inner| LinuxBackgroundSession { inner })
}

/// Mounts a blocking writable FUSE session without kernel writeback-cache semantics.
///
/// # Errors
///
/// Returns an error when the mountpoint cannot be opened or the FUSE session cannot be mounted.
pub fn mount_writable<B, S>(
    filesystem: LinuxWritableFilesystem<B, S>,
    mountpoint: impl AsRef<Path>,
    config: &LinuxMountConfig,
) -> io::Result<()>
where
    B: CloudFilesBackend + 'static,
    S: LinuxWritebackStore + 'static,
{
    let mut options = Config::default();
    options.n_threads = config.kernel_threads();
    options.clone_fd = config.fuse_device() == crate::LinuxFuseDevice::ClonedPerWorker;
    options.mount_options.extend([
        MountOption::DefaultPermissions,
        MountOption::NoDev,
        MountOption::NoSuid,
        MountOption::NoExec,
        MountOption::FSName(config.filesystem_name().to_owned()),
    ]);
    if let Some(subtype) = config.subtype() {
        options
            .mount_options
            .push(MountOption::Subtype(subtype.to_owned()));
    }
    fuser::mount(filesystem, mountpoint, &options)
}

/// Spawns a writable direct-I/O FUSE session with a kernel invalidation handle.
///
/// # Errors
///
/// Returns an error when the mountpoint cannot be opened or the background FUSE session cannot be
/// started.
pub fn spawn_mount_writable<B, S>(
    filesystem: LinuxWritableFilesystem<B, S>,
    mountpoint: impl AsRef<Path>,
    config: &LinuxMountConfig,
) -> io::Result<LinuxBackgroundSession>
where
    B: CloudFilesBackend + 'static,
    S: LinuxWritebackStore + 'static,
{
    let mut options = Config::default();
    options.n_threads = config.kernel_threads();
    options.clone_fd = config.fuse_device() == crate::LinuxFuseDevice::ClonedPerWorker;
    options.mount_options.extend([
        MountOption::DefaultPermissions,
        MountOption::NoDev,
        MountOption::NoSuid,
        MountOption::NoExec,
        MountOption::FSName(config.filesystem_name().to_owned()),
    ]);
    if let Some(subtype) = config.subtype() {
        options
            .mount_options
            .push(MountOption::Subtype(subtype.to_owned()));
    }
    fuser::spawn_mount(filesystem, mountpoint, &options)
        .map(|inner| LinuxBackgroundSession { inner })
}

// This adapter has fixed per-mount ownership and does not negotiate killpriv-v2.
// Reject idmapped/privilege requests it cannot honor before enqueueing mutations.
fn check_creation_privileges(
    policy: &crate::LinuxAttributePolicy,
    owner: Owner,
) -> std::result::Result<(), Errno> {
    if owner.uid != policy.uid() || owner.gid != policy.gid() {
        return Err(Errno::ENOSYS);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::{LinuxAttributePolicy, native::check_creation_privileges};
    use fuser::{Errno, Owner};
    #[test]
    fn creation_rejects_unrepresentable_owner_or_privilege_changes() {
        let policy =
            LinuxAttributePolicy::new(1000, 1001, 0o600, 0o700, std::time::Duration::ZERO).unwrap();
        let owner = Owner {
            uid: 1000,
            gid: 1001,
        };
        assert_eq!(check_creation_privileges(&policy, owner), Ok(()));
        for owner in [Owner { uid: 0, ..owner }, Owner { gid: 0, ..owner }] {
            assert_eq!(
                check_creation_privileges(&policy, owner),
                Err(Errno::ENOSYS)
            );
        }
    }
}
