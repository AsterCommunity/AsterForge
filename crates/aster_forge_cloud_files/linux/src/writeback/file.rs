//! Writable file handles: open, read, write, truncate, sync, release, and dirty-snapshot recovery.

use aster_forge_cloud_files_core::{CloudFilesBackend, CloudItemKey, LocalContentSnapshot};
use bytes::Bytes;

use super::{
    LinuxFileAccess, LinuxSyncScope, LinuxWritableEngine, LinuxWriteCommit, LinuxWriteSession,
    LinuxWriteSessionId, LinuxWritebackStore, OpenFile, lock,
};
use crate::{LinuxCloudFilesError, LinuxFileHandle, LinuxInode, LinuxNode, Result};

/// Where an opened writeback session came from: recovered from the store, or opened now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionOrigin {
    Recovered,
    Opened,
}

/// What produced a writeback commit: a write or truncate, or a flush or fsync.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CommitSource {
    Write,
    Sync,
}

impl<B, S> LinuxWritableEngine<B, S>
where
    B: CloudFilesBackend + 'static,
    S: LinuxWritebackStore + 'static,
{
    /// Opens an existing file for remote reads or durable local writeback.
    /// # Errors
    ///
    /// Returns an error when validation fails or an underlying backend, store, or platform
    /// operation fails.
    pub async fn open_file(
        &self,
        inode: LinuxInode,
        access: LinuxFileAccess,
    ) -> Result<LinuxFileHandle> {
        let (namespace, created, remote) = {
            let state = lock(&self.inner.state);
            (
                state.namespace_by_inode.get(&inode).cloned(),
                state.created_by_inode.get(&inode).cloned(),
                state.remote_by_inode.get(&inode).cloned(),
            )
        };
        let node = match (namespace.as_ref(), created.as_ref(), remote.as_ref()) {
            (Some(item), _, _) => self
                .inner
                .readonly
                .node_from_item_and_record(item.item(), item.inode_record())?,
            (None, Some(created), _) => self
                .inner
                .readonly
                .node_from_item_and_record(created.item(), created.inode_record())?,
            (None, None, Some(remote)) => self
                .inner
                .readonly
                .node_from_item_and_record(remote.item(), remote.inode_record())?,
            (None, None, None) => self.inner.readonly.getattr(inode).await?,
        };
        if node.attributes().kind() != crate::LinuxNodeKind::File {
            return Err(LinuxCloudFilesError::NotFile);
        }
        let key = node.key().clone();
        let (session, origin) = match self
            .inner
            .store
            .open_recovered(&key, self.inner.session_generation)
            .await?
        {
            Some(session) => (session, SessionOrigin::Recovered),
            None if created.is_some() => {
                let namespace_store = self
                    .inner
                    .namespace_store
                    .as_ref()
                    .ok_or(LinuxCloudFilesError::NamespaceMutationNotConfigured)?;
                (
                    namespace_store
                        .open_created_file(&key, self.inner.session_generation)
                        .await?,
                    SessionOrigin::Opened,
                )
            }
            None => {
                let (request, content) = match remote.as_ref() {
                    Some(remote) => {
                        self.inner
                            .readonly
                            .hydrate_item_for_write(remote.item(), self.inner.session_generation)
                            .await?
                    }
                    None => {
                        self.inner
                            .readonly
                            .hydrate_for_write(inode, self.inner.session_generation)
                            .await?
                    }
                };
                (
                    self.inner.store.open_existing(&request, content).await?,
                    SessionOrigin::Opened,
                )
            }
        };
        self.validate_opened_session(inode, &key, &session, origin)?;
        let opened = OpenFile::Writeback {
            inode,
            access,
            session: session.id().clone(),
            size: session.size(),
            generation: session.snapshot().map(LocalContentSnapshot::generation),
        };
        let mut state = lock(&self.inner.state);
        let handle = state.allocate()?;
        state.files.insert(handle, opened);
        Ok(handle)
    }

    /// Reads from the remote revision or current durable staging, depending on the handle mode.
    /// # Errors
    ///
    /// Returns an error when validation fails or an underlying backend, store, or platform
    /// operation fails.
    pub async fn read_file(
        &self,
        inode: LinuxInode,
        handle: LinuxFileHandle,
        offset: u64,
        size: u32,
    ) -> Result<Bytes> {
        let opened = {
            let state = lock(&self.inner.state);
            state
                .files
                .get(&handle)
                .cloned()
                .ok_or(LinuxCloudFilesError::StaleHandle)?
        };
        match opened {
            OpenFile::Writeback {
                inode: opened_inode,
                access,
                session,
                size: logical_size,
                ..
            } if opened_inode == inode && access.readable() => {
                if size == 0 || offset >= logical_size {
                    return Ok(Bytes::new());
                }
                // `offset < logical_size` here.
                let expected = u64::from(size).min(logical_size.saturating_sub(offset));
                let bytes = self.inner.store.read(&session, offset, size).await?;
                #[expect(
                    clippy::map_err_ignore,
                    reason = "`TryFromIntError` says only that the length does not fit, which the \
                              reason says"
                )]
                let actual = u64::try_from(bytes.len()).map_err(|_| {
                    LinuxCloudFilesError::InvalidBackendResponse {
                        reason: "writeback read length cannot be represented as u64",
                    }
                })?;
                if actual != expected {
                    return Err(LinuxCloudFilesError::InvalidBackendResponse {
                        reason: "writeback read returned a partial non-EOF range",
                    });
                }
                Ok(bytes)
            }
            OpenFile::Writeback { access, .. } if !access.readable() => {
                Err(LinuxCloudFilesError::AccessModeMismatch)
            }
            OpenFile::Writeback { .. } => Err(LinuxCloudFilesError::StaleHandle),
        }
    }

    /// Durably applies a positioned write before reporting accepted bytes to FUSE.
    /// # Errors
    ///
    /// Returns an error when validation fails or an underlying backend, store, or platform
    /// operation fails.
    pub async fn write_file(
        &self,
        inode: LinuxInode,
        handle: LinuxFileHandle,
        offset: u64,
        bytes: Bytes,
    ) -> Result<u32> {
        #[expect(
            clippy::map_err_ignore,
            reason = "`TryFromIntError` says only that the length does not fit, which the reason \
                      says"
        )]
        let byte_count =
            u32::try_from(bytes.len()).map_err(|_| LinuxCloudFilesError::InvalidConfiguration {
                reason: "FUSE write length cannot be represented as u32",
            })?;
        if bytes.is_empty() {
            return Ok(0);
        }
        let end = offset.checked_add(u64::from(byte_count)).ok_or(
            LinuxCloudFilesError::InvalidConfiguration {
                reason: "FUSE write range exceeds u64",
            },
        )?;
        let session = self.write_session(inode, handle)?;
        let commit = self.inner.store.write(&session, offset, bytes).await?;
        self.apply_commit(handle, inode, commit, Some(end), CommitSource::Write)?;
        Ok(byte_count)
    }

    /// Durably truncates or extends the staged file.
    /// # Errors
    ///
    /// Returns an error when validation fails or an underlying backend, store, or platform
    /// operation fails.
    pub async fn truncate_file(
        &self,
        inode: LinuxInode,
        handle: LinuxFileHandle,
        size: u64,
    ) -> Result<LinuxNode> {
        let session = self.write_session(inode, handle)?;
        let commit = self.inner.store.truncate(&session, size).await?;
        self.apply_commit(handle, inode, commit, Some(size), CommitSource::Write)?;
        self.getattr(inode, Some(handle)).await
    }

    /// Opens, truncates, and releases one existing file for handle-less `setattr` requests.
    /// # Errors
    ///
    /// Returns an error when validation fails or an underlying backend, store, or platform
    /// operation fails.
    pub async fn truncate_once(&self, inode: LinuxInode, size: u64) -> Result<LinuxNode> {
        let handle = self.open_file(inode, LinuxFileAccess::Write).await?;
        let result = self.truncate_file(inode, handle, size).await;
        let release = self.release_file(handle).await;
        match (result, release) {
            (Ok(node), Ok(())) => Ok(node),
            (Err(error), _) | (Ok(_), Err(error)) => Err(error),
        }
    }

    /// Applies an idempotent flush or explicit fsync durability boundary.
    /// # Errors
    ///
    /// Returns an error when validation fails or an underlying backend, store, or platform
    /// operation fails.
    pub async fn sync_file(
        &self,
        inode: LinuxInode,
        handle: LinuxFileHandle,
        scope: LinuxSyncScope,
    ) -> Result<()> {
        let Some(session) = self.sync_session(inode, handle)? else {
            return Ok(());
        };
        if let Some(commit) = self.inner.store.sync(&session, scope).await? {
            self.apply_commit(handle, inode, commit, None, CommitSource::Sync)?;
        }
        Ok(())
    }

    fn sync_session(
        &self,
        inode: LinuxInode,
        handle: LinuxFileHandle,
    ) -> Result<Option<LinuxWriteSessionId>> {
        let state = lock(&self.inner.state);
        match state.files.get(&handle) {
            Some(OpenFile::Writeback {
                inode: opened_inode,
                access,
                session,
                ..
            }) if *opened_inode == inode && access.writable() => Ok(Some(session.clone())),
            Some(OpenFile::Writeback {
                inode: opened_inode,
                access: LinuxFileAccess::Read,
                ..
            }) if *opened_inode == inode => Ok(None),
            Some(OpenFile::Writeback { .. }) | None => Err(LinuxCloudFilesError::StaleHandle),
        }
    }

    /// Releases one file handle and its product-owned writeback session.
    /// # Errors
    ///
    /// Returns an error when validation fails or an underlying backend, store, or platform
    /// operation fails.
    pub async fn release_file(&self, handle: LinuxFileHandle) -> Result<()> {
        let opened = lock(&self.inner.state)
            .files
            .remove(&handle)
            .ok_or(LinuxCloudFilesError::StaleHandle)?;
        match opened {
            OpenFile::Writeback { session, .. } => {
                self.inner.store.close(&session).await?;
                Ok(())
            }
        }
    }

    fn write_session(
        &self,
        inode: LinuxInode,
        handle: LinuxFileHandle,
    ) -> Result<LinuxWriteSessionId> {
        let state = lock(&self.inner.state);
        match state.files.get(&handle) {
            Some(OpenFile::Writeback {
                inode: opened_inode,
                access,
                session,
                ..
            }) if *opened_inode == inode && access.writable() => Ok(session.clone()),
            Some(OpenFile::Writeback { .. }) => Err(LinuxCloudFilesError::AccessModeMismatch),
            None => Err(LinuxCloudFilesError::StaleHandle),
        }
    }

    fn item_key(&self, inode: LinuxInode) -> Result<CloudItemKey> {
        let state = lock(&self.inner.state);
        if let Some(created) = state.created_by_inode.get(&inode) {
            return Ok(created.item().key().clone());
        }
        if let Some(item) = state.namespace_by_inode.get(&inode) {
            return Ok(item.item().key().clone());
        }
        if let Some(item) = state.remote_by_inode.get(&inode) {
            return Ok(item.item().key().clone());
        }
        self.inner
            .readonly
            .inode_table()
            .by_inode(inode)
            .map(|record| record.key().clone())
            .ok_or(LinuxCloudFilesError::UnknownInode { inode: inode.get() })
    }

    pub(super) fn restore_dirty_snapshots(
        &self,
        snapshots: Vec<LocalContentSnapshot>,
    ) -> Result<()> {
        let mut state = lock(&self.inner.state);
        for snapshot in snapshots {
            if snapshot.item_key().scope() != self.inner.readonly.inode_table().scope() {
                return Err(LinuxCloudFilesError::ScopeMismatch);
            }
            let inode = match self
                .inner
                .readonly
                .inode_table()
                .by_key(snapshot.item_key())
            {
                Some(record) => record.inode(),
                None => state
                    .created_by_key
                    .get(snapshot.item_key())
                    .or_else(|| state.namespace_by_key.get(snapshot.item_key()))
                    .or_else(|| state.remote_by_key.get(snapshot.item_key()))
                    .copied()
                    .ok_or(LinuxCloudFilesError::InvalidBackendResponse {
                        reason:
                            "writeback recovery returned an item without a restored inode record",
                    })?,
            };
            if inode == crate::LINUX_ROOT_INODE {
                return Err(LinuxCloudFilesError::InvalidBackendResponse {
                    reason: "writeback recovery returned a dirty snapshot for the mount root",
                });
            }
            if state
                .dirty_snapshots
                .insert(inode, snapshot.clone())
                .is_some_and(|previous| previous != snapshot)
            {
                return Err(LinuxCloudFilesError::InvalidBackendResponse {
                    reason: "writeback recovery returned conflicting snapshots for one inode",
                });
            }
        }
        Ok(())
    }

    fn validate_opened_session(
        &self,
        inode: LinuxInode,
        key: &CloudItemKey,
        session: &LinuxWriteSession,
        origin: SessionOrigin,
    ) -> Result<()> {
        if session.key() != key {
            return Err(LinuxCloudFilesError::InvalidBackendResponse {
                reason: "writeback store opened a different stable item identity",
            });
        }
        if session.session_generation() != self.inner.session_generation {
            return Err(LinuxCloudFilesError::InvalidBackendResponse {
                reason: "writeback store opened a session for a different mount generation",
            });
        }
        let Some(snapshot) = session.snapshot() else {
            if origin == SessionOrigin::Recovered {
                return Err(LinuxCloudFilesError::InvalidBackendResponse {
                    reason: "recovered writeback session omitted its immutable dirty snapshot",
                });
            }
            return Ok(());
        };
        if snapshot.item_key() != key || snapshot.size() != session.size() {
            return Err(LinuxCloudFilesError::InvalidBackendResponse {
                reason: "writeback session snapshot did not match its item or logical size",
            });
        }
        let mut state = lock(&self.inner.state);
        match state.dirty_snapshots.get(&inode) {
            Some(current) if current.generation() > snapshot.generation() => {
                return Err(LinuxCloudFilesError::InvalidBackendResponse {
                    reason: "recovered writeback session regressed the active dirty generation",
                });
            }
            Some(current)
                if current.generation() == snapshot.generation() && current != snapshot =>
            {
                return Err(LinuxCloudFilesError::InvalidBackendResponse {
                    reason: "one dirty generation identified different immutable snapshots",
                });
            }
            _ => {
                state.dirty_snapshots.insert(inode, snapshot.clone());
            }
        }
        Ok(())
    }

    fn apply_commit(
        &self,
        handle: LinuxFileHandle,
        inode: LinuxInode,
        commit: LinuxWriteCommit,
        minimum_size: Option<u64>,
        source: CommitSource,
    ) -> Result<()> {
        // A sync may confirm the generation a write already applied; a write must advance it.
        let allow_same_generation = source == CommitSource::Sync;
        let snapshot = commit.into_snapshot();
        let expected_key = self.item_key(inode)?;
        if snapshot.item_key() != &expected_key {
            return Err(LinuxCloudFilesError::InvalidBackendResponse {
                reason: "writeback commit returned a different stable item identity",
            });
        }
        if minimum_size.is_some_and(|minimum| snapshot.size() < minimum) {
            return Err(LinuxCloudFilesError::InvalidBackendResponse {
                reason: "writeback commit size omitted accepted bytes",
            });
        }
        let mut state = lock(&self.inner.state);
        let (opened_inode, previous_generation) = match state.files.get(&handle) {
            Some(OpenFile::Writeback {
                inode, generation, ..
            }) => (*inode, *generation),
            None => return Err(LinuxCloudFilesError::StaleHandle),
        };
        if opened_inode != inode {
            return Err(LinuxCloudFilesError::StaleHandle);
        }
        if previous_generation.is_some_and(|previous| {
            snapshot.generation() < previous
                || (!allow_same_generation && snapshot.generation() == previous)
        }) {
            return Err(LinuxCloudFilesError::InvalidBackendResponse {
                reason: "writeback commit did not advance the immutable local generation",
            });
        }
        let current = state.dirty_snapshots.get(&inode).cloned();
        if allow_same_generation
            && current.as_ref().is_some_and(|current| {
                snapshot.generation() == current.generation() && current != &snapshot
            })
        {
            return Err(LinuxCloudFilesError::InvalidBackendResponse {
                reason: "one dirty generation identified different immutable snapshots",
            });
        }
        if current.as_ref().is_some_and(|current| {
            snapshot.generation() < current.generation()
                || (!allow_same_generation && snapshot.generation() == current.generation())
        }) {
            if allow_same_generation
                && current
                    .as_ref()
                    .is_some_and(|current| snapshot.generation() < current.generation())
            {
                return Ok(());
            }
            return Err(LinuxCloudFilesError::InvalidBackendResponse {
                reason: "writeback commit did not advance the active dirty generation",
            });
        }
        let Some(OpenFile::Writeback {
            size, generation, ..
        }) = state.files.get_mut(&handle)
        else {
            return Err(LinuxCloudFilesError::StaleHandle);
        };
        *size = snapshot.size();
        *generation = Some(snapshot.generation());
        if current
            .as_ref()
            .is_none_or(|current| snapshot.generation() >= current.generation())
        {
            state.dirty_snapshots.insert(inode, snapshot);
        }
        Ok(())
    }
}
