//! Native `fuser` callbacks for the writable engine, including durable namespace mutations.

use std::{ffi::OsStr, time::SystemTime};

use aster_forge_cloud_files_core::CloudFilesBackend;
use fuser::{
    BsdFileFlags, Errno, FileHandle, FileType, Filesystem, FopenFlags, Generation, INodeNo,
    LockOwner, OpenFlags, Owner, RenameFlags, ReplyAttr, ReplyCreate, ReplyData, ReplyDirectory,
    ReplyEmpty, ReplyEntry, ReplyOpen, ReplyWrite, Request, TimeOrNow, WriteFlags,
};
use tokio::runtime::Handle;

use super::{
    check_creation_privileges, errno, file_access, file_attr, file_type, rejection_errno,
    reply_entry, request_inode,
};
use crate::{
    LinuxDirectoryHandle, LinuxFileHandle, LinuxNodeKind, LinuxRenameMode, LinuxRequestDispatcher,
    LinuxSyncScope, LinuxWritableEngine, LinuxWritebackStore, Result,
};

/// Native writable FUSE filesystem with direct-I/O writeback and optional durable create.
pub struct LinuxWritableFilesystem<B, S> {
    engine: LinuxWritableEngine<B, S>,
    dispatcher: LinuxRequestDispatcher,
}

impl<B, S> LinuxWritableFilesystem<B, S>
where
    B: CloudFilesBackend + 'static,
    S: LinuxWritebackStore + 'static,
{
    /// Creates a native writable filesystem without mounting it.
    ///
    /// # Errors
    ///
    /// Returns an error when `max_in_flight` is zero and the bounded dispatcher cannot be
    /// constructed.
    pub fn new(
        engine: LinuxWritableEngine<B, S>,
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

impl<B, S> Filesystem for LinuxWritableFilesystem<B, S>
where
    B: CloudFilesBackend + 'static,
    S: LinuxWritebackStore + 'static,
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
        let ttl = engine.readonly().attribute_policy().cache_ttl();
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
        handle: Option<FileHandle>,
        reply: ReplyAttr,
    ) {
        let inode = match request_inode(inode) {
            Ok(inode) => inode,
            Err(error) => {
                reply.error(errno(error.error_code()));
                return;
            }
        };
        let handle = match handle
            .map(|handle| LinuxFileHandle::new(u64::from(handle)))
            .transpose()
        {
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
        let ttl = engine.readonly().attribute_policy().cache_ttl();
        reservation.spawn(async move {
            match engine.getattr(inode, handle).await {
                Ok(node) => reply.attr(&ttl, &file_attr(node.attributes())),
                Err(error) => reply.error(errno(error.error_code())),
            }
        });
    }

    fn setattr(
        &self,
        _request: &Request,
        inode: INodeNo,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        status_change_time: Option<SystemTime>,
        handle: Option<FileHandle>,
        creation_time: Option<SystemTime>,
        attribute_change_time: Option<SystemTime>,
        backup_time: Option<SystemTime>,
        flags: Option<BsdFileFlags>,
        kill_suid_gid: bool,
        reply: ReplyAttr,
    ) {
        if kill_suid_gid
            || mode.is_some()
            || uid.is_some()
            || gid.is_some()
            || atime.is_some()
            || mtime.is_some()
            || status_change_time.is_some()
            || creation_time.is_some()
            || attribute_change_time.is_some()
            || backup_time.is_some()
            || flags.is_some()
        {
            reply.error(Errno::ENOSYS);
            return;
        }
        let Some(size) = size else {
            reply.error(Errno::EINVAL);
            return;
        };
        let inode = match request_inode(inode) {
            Ok(inode) => inode,
            Err(error) => {
                reply.error(errno(error.error_code()));
                return;
            }
        };
        let handle = match handle
            .map(|handle| LinuxFileHandle::new(u64::from(handle)))
            .transpose()
        {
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
        let ttl = engine.readonly().attribute_policy().cache_ttl();
        reservation.spawn(async move {
            let result = match handle {
                Some(handle) => engine.truncate_file(inode, handle, size).await,
                None => engine.truncate_once(inode, size).await,
            };
            match result {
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
        let access = file_access(flags.acc_mode());
        reservation.spawn(async move {
            match engine.open_file(inode, access).await {
                Ok(handle) => reply.opened(FileHandle(handle.get()), FopenFlags::FOPEN_DIRECT_IO),
                Err(error) => reply.error(errno(error.error_code())),
            }
        });
    }

    fn create(
        &self,
        _request: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        flags: i32,
        kill_suid_gid: bool,
        owner: Owner,
        reply: ReplyCreate,
    ) {
        // A kernel-requested SUID/SGID kill is a privilege change this adapter cannot honor.
        if kill_suid_gid {
            reply.error(Errno::ENOSYS);
            return;
        }
        if let Err(error) =
            check_creation_privileges(self.engine.readonly().attribute_policy(), owner)
        {
            reply.error(error);
            return;
        }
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
        let access = file_access(OpenFlags(flags).acc_mode());
        let ttl = engine.readonly().attribute_policy().cache_ttl();
        reservation.spawn(async move {
            match engine.create_file(parent, &name, mode, umask, access).await {
                Ok((node, handle)) => reply.created(
                    &ttl,
                    &file_attr(node.attributes()),
                    Generation(node.generation().get()),
                    FileHandle(handle.get()),
                    FopenFlags::FOPEN_DIRECT_IO,
                ),
                Err(error) => reply.error(errno(error.error_code())),
            }
        });
    }

    fn mkdir(
        &self,
        _request: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        owner: Owner,
        reply: ReplyEntry,
    ) {
        if let Err(error) =
            check_creation_privileges(self.engine.readonly().attribute_policy(), owner)
        {
            reply.error(error);
            return;
        }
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
        let ttl = engine.readonly().attribute_policy().cache_ttl();
        reservation.spawn(async move {
            match engine.create_directory(parent, &name, mode, umask).await {
                Ok(node) => reply_entry(reply, ttl, &node),
                Err(error) => reply.error(errno(error.error_code())),
            }
        });
    }

    fn unlink(&self, _request: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        self.remove_request(parent, name, LinuxNodeKind::File, reply);
    }

    fn rmdir(&self, _request: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        self.remove_request(parent, name, LinuxNodeKind::Directory, reply);
    }

    fn rename(
        &self,
        _request: &Request,
        parent: INodeNo,
        name: &OsStr,
        new_parent: INodeNo,
        new_name: &OsStr,
        flags: RenameFlags,
        _owner: Option<Owner>,
        reply: ReplyEmpty,
    ) {
        if flags.intersects(RenameFlags::RENAME_EXCHANGE | RenameFlags::RENAME_WHITEOUT) {
            reply.error(Errno::ENOSYS);
            return;
        }
        let result = request_inode(parent)
            .and_then(|parent| request_inode(new_parent).map(|new_parent| (parent, new_parent)));
        let (parent, new_parent) = match result {
            Ok(result) => result,
            Err(error) => {
                reply.error(errno(error.error_code()));
                return;
            }
        };
        let (Some(name), Some(new_name)) = (
            name.to_str().map(str::to_owned),
            new_name.to_str().map(str::to_owned),
        ) else {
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
        let mode = if flags.contains(RenameFlags::RENAME_NOREPLACE) {
            LinuxRenameMode::NoReplace
        } else {
            LinuxRenameMode::Replace
        };
        reservation.spawn(async move {
            match engine
                .rename(parent, &name, new_parent, &new_name, mode)
                .await
            {
                Ok(()) => reply.ok(),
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
        let result = request_inode(inode).and_then(|inode| {
            LinuxFileHandle::new(u64::from(handle)).map(|handle| (inode, handle))
        });
        let (inode, handle) = match result {
            Ok(result) => result,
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
        inode: INodeNo,
        handle: FileHandle,
        offset: u64,
        data: &[u8],
        _write_flags: WriteFlags,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        let result = request_inode(inode).and_then(|inode| {
            LinuxFileHandle::new(u64::from(handle)).map(|handle| (inode, handle))
        });
        let (inode, handle) = match result {
            Ok(result) => result,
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
        let bytes = bytes::Bytes::copy_from_slice(data);
        reservation.spawn(async move {
            match engine.write_file(inode, handle, offset, bytes).await {
                Ok(written) => reply.written(written),
                Err(error) => reply.error(errno(error.error_code())),
            }
        });
    }

    fn flush(
        &self,
        _request: &Request,
        inode: INodeNo,
        handle: FileHandle,
        _lock_owner: LockOwner,
        reply: ReplyEmpty,
    ) {
        self.sync_request(inode, handle, LinuxSyncScope::DataAndMetadata, reply);
    }

    fn fsync(
        &self,
        _request: &Request,
        inode: INodeNo,
        handle: FileHandle,
        data_only: bool,
        reply: ReplyEmpty,
    ) {
        let scope = if data_only {
            LinuxSyncScope::DataOnly
        } else {
            LinuxSyncScope::DataAndMetadata
        };
        self.sync_request(inode, handle, scope, reply);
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
        let Ok(handle) = LinuxFileHandle::new(u64::from(handle)) else {
            reply.ok();
            return;
        };
        let engine = self.engine.clone();
        self.dispatcher.spawn_cleanup(async move {
            let _result = engine.release_file(handle).await;
            reply.ok();
        });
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
        index = index.saturating_add(1);
        if !full && index >= start {
            full = reply.add(
                INodeNo(snapshot.parent().get()),
                2,
                FileType::Directory,
                "..",
            );
        }
        index = index.saturating_add(1);
        for entry in snapshot.entries() {
            if full {
                break;
            }
            let Ok(next) = u64::try_from(index.saturating_add(1)) else {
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
            index = index.saturating_add(1);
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

impl<B, S> LinuxWritableFilesystem<B, S>
where
    B: CloudFilesBackend + 'static,
    S: LinuxWritebackStore + 'static,
{
    fn sync_request(
        &self,
        inode: INodeNo,
        handle: FileHandle,
        scope: LinuxSyncScope,
        reply: ReplyEmpty,
    ) {
        let result = request_inode(inode).and_then(|inode| {
            LinuxFileHandle::new(u64::from(handle)).map(|handle| (inode, handle))
        });
        let (inode, handle) = match result {
            Ok(result) => result,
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
            match engine.sync_file(inode, handle, scope).await {
                Ok(()) => reply.ok(),
                Err(error) => reply.error(errno(error.error_code())),
            }
        });
    }

    fn remove_request(
        &self,
        parent: INodeNo,
        name: &OsStr,
        kind: LinuxNodeKind,
        reply: ReplyEmpty,
    ) {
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
        reservation.spawn(async move {
            match engine.remove(parent, &name, kind).await {
                Ok(()) => reply.ok(),
                Err(error) => reply.error(errno(error.error_code())),
            }
        });
    }
}
