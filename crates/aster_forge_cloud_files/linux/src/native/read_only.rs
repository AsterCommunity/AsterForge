//! Native `fuser` callbacks for the read-only engine.

use std::ffi::OsStr;

use aster_forge_cloud_files_core::CloudFilesBackend;
use fuser::{
    Errno, FileHandle, FileType, Filesystem, FopenFlags, INodeNo, LockOwner, OpenAccMode,
    OpenFlags, ReplyAttr, ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyOpen, ReplyWrite,
    Request, WriteFlags,
};
use tokio::runtime::Handle;

use super::{errno, file_attr, file_type, rejection_errno, reply_entry, request_inode};
use crate::{
    LinuxDirectoryHandle, LinuxFileHandle, LinuxPageCache, LinuxReadOnlyEngine,
    LinuxRequestDispatcher, Result,
};

/// Native FUSE filesystem that delegates all remote work to a bounded explicit runtime.
pub struct LinuxReadOnlyFilesystem<B> {
    engine: LinuxReadOnlyEngine<B>,
    dispatcher: LinuxRequestDispatcher,
}

impl<B> LinuxReadOnlyFilesystem<B>
where
    B: CloudFilesBackend + 'static,
{
    /// Creates a native filesystem without mounting it.
    ///
    /// # Errors
    ///
    /// Returns an error when `max_in_flight` is zero and the bounded dispatcher cannot be
    /// constructed.
    pub fn new(
        engine: LinuxReadOnlyEngine<B>,
        runtime: Handle,
        max_in_flight: usize,
    ) -> Result<Self> {
        Ok(Self {
            engine,
            dispatcher: LinuxRequestDispatcher::new(runtime, max_in_flight)?,
        })
    }

    /// Returns the shared dispatcher for metrics and controlled shutdown.
    #[must_use]
    pub const fn dispatcher(&self) -> &LinuxRequestDispatcher {
        &self.dispatcher
    }
}

impl<B> Filesystem for LinuxReadOnlyFilesystem<B>
where
    B: CloudFilesBackend + 'static,
{
    fn destroy(&mut self) {
        self.dispatcher.close();
    }

    fn lookup(&self, _request: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let parent = match request_inode(parent) {
            Ok(parent) => parent,
            Err(error) => {
                reply.error(errno(error.error_code()));
                return;
            }
        };
        let Some(name) = name.to_str().map(str::to_owned) else {
            reply.error(Errno::EINVAL);
            return;
        };
        let reservation = match self.dispatcher.reserve() {
            Ok(reservation) => reservation,
            Err(rejection) => {
                reply.error(rejection_errno(rejection));
                return;
            }
        };
        let engine = self.engine.clone();
        let ttl = engine.attribute_policy().cache_ttl();
        reservation.spawn(async move {
            match engine.lookup(parent, &name).await {
                Ok(node) => reply_entry(reply, ttl, &node),
                Err(error) => reply.error(errno(error.error_code())),
            }
        });
    }

    fn getattr(
        &self,
        _request: &Request,
        inode: INodeNo,
        _handle: Option<FileHandle>,
        reply: ReplyAttr,
    ) {
        let inode = match request_inode(inode) {
            Ok(inode) => inode,
            Err(error) => {
                reply.error(errno(error.error_code()));
                return;
            }
        };
        let reservation = match self.dispatcher.reserve() {
            Ok(reservation) => reservation,
            Err(rejection) => {
                reply.error(rejection_errno(rejection));
                return;
            }
        };
        let engine = self.engine.clone();
        let ttl = engine.attribute_policy().cache_ttl();
        reservation.spawn(async move {
            match engine.getattr(inode).await {
                Ok(node) => reply.attr(&ttl, &file_attr(node.attributes())),
                Err(error) => reply.error(errno(error.error_code())),
            }
        });
    }

    fn open(
        &self,
        _request: &Request,
        inode: INodeNo,
        flags: OpenFlags,
        kill_suid_gid: bool,
        reply: ReplyOpen,
    ) {
        if kill_suid_gid {
            reply.error(Errno::ENOSYS);
            return;
        }
        if flags.acc_mode() != OpenAccMode::O_RDONLY {
            reply.error(Errno::EROFS);
            return;
        }
        let inode = match request_inode(inode) {
            Ok(inode) => inode,
            Err(error) => {
                reply.error(errno(error.error_code()));
                return;
            }
        };
        let reservation = match self.dispatcher.reserve() {
            Ok(reservation) => reservation,
            Err(rejection) => {
                reply.error(rejection_errno(rejection));
                return;
            }
        };
        let engine = self.engine.clone();
        reservation.spawn(async move {
            match engine.open_file(inode).await {
                Ok(opened) => {
                    // Page cache and kernel read-ahead wherever the revision allows it; see
                    // `LinuxPageCache`.
                    let cache = match opened.page_cache() {
                        LinuxPageCache::Keep => FopenFlags::FOPEN_KEEP_CACHE,
                        LinuxPageCache::Replace => FopenFlags::empty(),
                        LinuxPageCache::Bypass => FopenFlags::FOPEN_DIRECT_IO,
                    };
                    reply.opened(
                        FileHandle(opened.handle().get()),
                        cache | FopenFlags::FOPEN_NOFLUSH,
                    );
                }
                Err(error) => reply.error(errno(error.error_code())),
            }
        });
    }

    fn read(
        &self,
        _request: &Request,
        inode: INodeNo,
        handle: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let inode = match request_inode(inode) {
            Ok(inode) => inode,
            Err(error) => {
                reply.error(errno(error.error_code()));
                return;
            }
        };
        let handle = match LinuxFileHandle::new(u64::from(handle)) {
            Ok(handle) => handle,
            Err(error) => {
                reply.error(errno(error.error_code()));
                return;
            }
        };
        let reservation = match self.dispatcher.reserve() {
            Ok(reservation) => reservation,
            Err(rejection) => {
                reply.error(rejection_errno(rejection));
                return;
            }
        };
        let engine = self.engine.clone();
        reservation.spawn(async move {
            match engine.read_file(inode, handle, offset, size).await {
                Ok(bytes) => reply.data(&bytes),
                Err(error) => reply.error(errno(error.error_code())),
            }
        });
    }

    fn write(
        &self,
        _request: &Request,
        _inode: INodeNo,
        _handle: FileHandle,
        _offset: u64,
        _data: &[u8],
        _write_flags: WriteFlags,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        reply.error(Errno::EROFS);
    }

    fn release(
        &self,
        _request: &Request,
        _inode: INodeNo,
        handle: FileHandle,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        if let Ok(handle) = LinuxFileHandle::new(u64::from(handle)) {
            let _result = self.engine.release_file(handle);
        }
        reply.ok();
    }

    fn opendir(&self, _request: &Request, inode: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        let inode = match request_inode(inode) {
            Ok(inode) => inode,
            Err(error) => {
                reply.error(errno(error.error_code()));
                return;
            }
        };
        let reservation = match self.dispatcher.reserve() {
            Ok(reservation) => reservation,
            Err(rejection) => {
                reply.error(rejection_errno(rejection));
                return;
            }
        };
        let engine = self.engine.clone();
        reservation.spawn(async move {
            match engine.open_directory(inode).await {
                Ok(handle) => reply.opened(FileHandle(handle.get()), FopenFlags::FOPEN_CACHE_DIR),
                Err(error) => reply.error(errno(error.error_code())),
            }
        });
    }

    fn readdir(
        &self,
        _request: &Request,
        inode: INodeNo,
        handle: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let result = request_inode(inode).and_then(|inode| {
            let handle = LinuxDirectoryHandle::new(u64::from(handle))?;
            self.engine
                .directory_snapshot(inode, handle)
                .map(|snapshot| (inode, snapshot))
        });
        let (inode, snapshot) = match result {
            Ok(result) => result,
            Err(error) => {
                reply.error(errno(error.error_code()));
                return;
            }
        };
        let Ok(start) = usize::try_from(offset) else {
            reply.ok();
            return;
        };
        let mut index = 0usize;
        let mut full = false;
        if index >= start {
            full = reply.add(INodeNo(inode.get()), 1, FileType::Directory, ".");
        }
        index += 1;
        if !full && index >= start {
            full = reply.add(
                INodeNo(snapshot.parent().get()),
                2,
                FileType::Directory,
                "..",
            );
        }
        index += 1;
        for entry in snapshot.entries() {
            if full {
                break;
            }
            let Ok(next) = u64::try_from(index + 1) else {
                break;
            };
            if index >= start {
                full = reply.add(
                    INodeNo(entry.inode().get()),
                    next,
                    file_type(entry.kind()),
                    entry.name(),
                );
            }
            index += 1;
        }
        reply.ok();
    }

    fn releasedir(
        &self,
        _request: &Request,
        _inode: INodeNo,
        handle: FileHandle,
        _flags: OpenFlags,
        reply: ReplyEmpty,
    ) {
        if let Ok(handle) = LinuxDirectoryHandle::new(u64::from(handle)) {
            let _result = self.engine.release_directory(handle);
        }
        reply.ok();
    }
}
