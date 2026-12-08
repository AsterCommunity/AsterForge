//! Attribute lookup, directory snapshots, and stable inode/key resolution for the writable engine.

use std::collections::HashSet;

use aster_forge_cloud_files_core::{
    CloudFilesBackend, CloudItem, CloudItemKey, LocalContentSnapshot,
};

use super::{LinuxWritableEngine, LinuxWritebackStore, OpenFile, WritableState, lock};
use crate::{
    LinuxCloudFilesError, LinuxDirectoryEntry, LinuxDirectoryHandle, LinuxDirectorySnapshot,
    LinuxFileHandle, LinuxInode, LinuxNode, Result,
};

impl<B, S> LinuxWritableEngine<B, S>
where
    B: CloudFilesBackend + 'static,
    S: LinuxWritebackStore + 'static,
{
    /// Loads attributes, overlaying the current staged size when a writable handle is supplied.
    /// # Errors
    ///
    /// Returns an error when validation fails or an underlying backend, store, or platform
    /// operation fails.
    pub async fn getattr(
        &self,
        inode: LinuxInode,
        handle: Option<LinuxFileHandle>,
    ) -> Result<LinuxNode> {
        let (namespace, created, remote, deleted) = {
            let state = lock(&self.inner.state);
            let restored_key = self
                .inner
                .readonly
                .inode_table()
                .by_inode(inode)
                .map(crate::LinuxInodeRecord::key);
            (
                state.namespace_by_inode.get(&inode).cloned(),
                state.created_by_inode.get(&inode).cloned(),
                state.remote_by_inode.get(&inode).cloned(),
                state.remote_deleted_inodes.contains(&inode)
                    || restored_key.is_some_and(|key| {
                        state.deleted_keys.contains(key) || state.remote_deleted_keys.contains(key)
                    })
                    || state.created_by_inode.get(&inode).is_some_and(|created| {
                        state.deleted_keys.contains(created.item().key())
                            || state.remote_deleted_keys.contains(created.item().key())
                    }),
            )
        };
        if deleted && namespace.is_none() && remote.is_none() {
            return Err(LinuxCloudFilesError::UnknownInode { inode: inode.get() });
        }
        let node = match (namespace, created, remote) {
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
        let size = match handle {
            Some(handle) => {
                let state = lock(&self.inner.state);
                match state.files.get(&handle) {
                    Some(OpenFile::Writeback {
                        inode: opened_inode,
                        size,
                        ..
                    }) if *opened_inode == inode => Some(*size),
                    _ => return Err(LinuxCloudFilesError::StaleHandle),
                }
            }
            None => lock(&self.inner.state)
                .dirty_snapshots
                .get(&inode)
                .map(LocalContentSnapshot::size),
        };
        Ok(match size {
            Some(size) => node.with_size(size),
            None => node,
        })
    }

    /// Resolves one child and overlays its current dirty staging size.
    /// # Errors
    ///
    /// Returns an error when validation fails or an underlying backend, store, or platform
    /// operation fails.
    pub async fn lookup(&self, parent: LinuxInode, name: &str) -> Result<LinuxNode> {
        crate::validate_linux_name(name)?;
        let parent_node = self.getattr(parent, None).await?;
        if parent_node.attributes().kind() != crate::LinuxNodeKind::Directory {
            return Err(LinuxCloudFilesError::NotDirectory);
        }
        let parent_key = parent_node.key();
        let (namespace, created, remote, tombstoned) = {
            let state = lock(&self.inner.state);
            let name_key = (parent_key.item_id().clone(), name.to_owned());
            (
                state
                    .namespace_by_name
                    .get(&name_key)
                    .and_then(|inode| state.namespace_by_inode.get(inode))
                    .cloned(),
                state
                    .created_by_name
                    .get(&name_key)
                    .and_then(|inode| state.created_by_inode.get(inode))
                    .cloned(),
                state
                    .remote_by_name
                    .get(&name_key)
                    .and_then(|inode| state.remote_by_inode.get(inode))
                    .cloned(),
                state.tombstones_by_name.contains_key(&name_key)
                    || state.remote_tombstones_by_name.contains_key(&name_key),
            )
        };
        let node = match (namespace, created, remote, tombstoned) {
            (Some(item), _, _, _) => self
                .inner
                .readonly
                .node_from_item_and_record(item.item(), item.inode_record())?,
            (None, Some(created), _, _) => self
                .inner
                .readonly
                .node_from_item_and_record(created.item(), created.inode_record())?,
            (None, None, Some(remote), _) => self
                .inner
                .readonly
                .node_from_item_and_record(remote.item(), remote.inode_record())?,
            (None, None, None, true) => {
                return Err(LinuxCloudFilesError::UnknownInode {
                    inode: parent.get(),
                });
            }
            (None, None, None, false) => self.inner.readonly.lookup(parent, name).await?,
        };
        let size = lock(&self.inner.state)
            .dirty_snapshots
            .get(&node.attributes().inode())
            .map(LocalContentSnapshot::size);
        Ok(match size {
            Some(size) => node.with_size(size),
            None => node,
        })
    }

    /// Opens a directory snapshot that includes durable local creates accepted before this call.
    /// # Errors
    ///
    /// Returns an error when validation fails or an underlying backend, store, or platform
    /// operation fails.
    #[expect(
        clippy::too_many_lines,
        reason = "the directory snapshot keeps backend, created, renamed, and tombstoned entries in one ordering pass"
    )]
    pub async fn open_directory(&self, inode: LinuxInode) -> Result<LinuxDirectoryHandle> {
        let node = self.getattr(inode, None).await?;
        if node.attributes().kind() != crate::LinuxNodeKind::Directory {
            return Err(LinuxCloudFilesError::NotDirectory);
        }
        let directory_item = match self.overlay_item(inode) {
            Some((item, _)) => item,
            None => self.inner.readonly.load_item_for_overlay(inode).await?,
        };
        let backend_children = self
            .inner
            .readonly
            .load_children_for_overlay(directory_item.key())
            .await?;
        let parent = match directory_item.parent_id() {
            Some(parent_id) => self
                .inode_for_key(&CloudItemKey::new(
                    directory_item.key().scope().clone(),
                    parent_id.clone(),
                ))
                .ok_or(LinuxCloudFilesError::MissingInodeRecord)?,
            None => inode,
        };
        let (tombstoned_names, overlay_names, mut local) = {
            let state = lock(&self.inner.state);
            let mut overlay_names = HashSet::new();
            let mut local = Vec::new();

            for (name, child_inode) in state.namespace_by_name.children(node.key().item_id()) {
                if let Some(item) = state.namespace_by_inode.get(child_inode) {
                    overlay_names.insert(name.to_owned());
                    local.push((
                        name.to_owned(),
                        item.item().clone(),
                        item.inode_record().clone(),
                    ));
                }
            }
            for (name, child_inode) in state.created_by_name.children(node.key().item_id()) {
                if !overlay_names.contains(name)
                    && let Some(created) = state.created_by_inode.get(child_inode)
                {
                    overlay_names.insert(name.to_owned());
                    local.push((
                        name.to_owned(),
                        created.item().clone(),
                        created.inode_record().clone(),
                    ));
                }
            }
            for (name, child_inode) in state.remote_by_name.children(node.key().item_id()) {
                if !overlay_names.contains(name)
                    && let Some(remote) = state.remote_by_inode.get(child_inode)
                {
                    overlay_names.insert(name.to_owned());
                    local.push((
                        name.to_owned(),
                        remote.item().clone(),
                        remote.inode_record().clone(),
                    ));
                }
            }

            let mut tombstoned_names = state
                .tombstones_by_name
                .children(node.key().item_id())
                .map(|(name, _)| name.to_owned())
                .chain(
                    state
                        .remote_tombstones_by_name
                        .children(node.key().item_id())
                        .map(|(name, ())| name.to_owned()),
                )
                .collect::<HashSet<_>>();
            // A current overlay entry is authoritative over an older tombstone for the same
            // parent/name. Transition code removes those tombstones, while this subtraction keeps
            // a restored legacy state internally consistent during migration.
            // TODO(1.0): this subtraction exists for restored legacy state, like the transition;
            // remove when no persisted state predating the overlay can be restored (#399).
            tombstoned_names.retain(|name| !overlay_names.contains(name));
            (tombstoned_names, overlay_names, local)
        };
        let mut entries = backend_children
            .into_iter()
            .filter(|item| {
                !tombstoned_names.contains(item.name()) && !overlay_names.contains(item.name())
            })
            .map(|item| {
                let record = self
                    .record_for_key(item.key())
                    .ok_or(LinuxCloudFilesError::MissingInodeRecord)?;
                let child = self
                    .inner
                    .readonly
                    .node_from_item_and_record(&item, &record)?;
                Ok(LinuxDirectoryEntry::from_node(
                    item.name().to_owned(),
                    &child,
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        local.retain(|(name, _, _)| !tombstoned_names.contains(name));
        local.sort_by(|left, right| left.0.cmp(&right.0));
        for (name, item, record) in local {
            if entries.iter().any(|entry| entry.name() == name) {
                return Err(LinuxCloudFilesError::InvalidBackendResponse {
                    reason: "durable overlay collided with another visible directory entry",
                });
            }
            let child = self
                .inner
                .readonly
                .node_from_item_and_record(&item, &record)?;
            entries.push(LinuxDirectoryEntry::from_node(name, &child));
        }
        let snapshot = LinuxDirectorySnapshot::with_entries(inode, parent, entries);
        let mut state = lock(&self.inner.state);
        let handle = state.allocate_directory()?;
        state.directories.insert(handle, snapshot);
        Ok(handle)
    }

    /// Returns the immutable writable-directory snapshot for one handle.
    /// # Errors
    ///
    /// Returns an error when validation fails or an underlying backend, store, or platform
    /// operation fails.
    pub fn directory_snapshot(
        &self,
        inode: LinuxInode,
        handle: LinuxDirectoryHandle,
    ) -> Result<LinuxDirectorySnapshot> {
        let state = lock(&self.inner.state);
        let snapshot = state
            .directories
            .get(&handle)
            .ok_or(LinuxCloudFilesError::StaleHandle)?;
        if snapshot.directory() != inode {
            return Err(LinuxCloudFilesError::StaleHandle);
        }
        Ok(snapshot.clone())
    }

    fn overlay_item(&self, inode: LinuxInode) -> Option<(CloudItem, crate::LinuxInodeRecord)> {
        let state = lock(&self.inner.state);
        if let Some(item) = state.namespace_by_inode.get(&inode) {
            return Some((item.item().clone(), item.inode_record().clone()));
        }
        if let Some(created) = state.created_by_inode.get(&inode) {
            return Some((created.item().clone(), created.inode_record().clone()));
        }
        state
            .remote_by_inode
            .get(&inode)
            .map(|entry| (entry.item().clone(), entry.inode_record().clone()))
    }

    fn record_for_key(&self, key: &CloudItemKey) -> Option<crate::LinuxInodeRecord> {
        let state = lock(&self.inner.state);
        self.record_for_key_in_state(&state, key)
    }

    pub(super) fn record_for_key_in_state(
        &self,
        state: &WritableState,
        key: &CloudItemKey,
    ) -> Option<crate::LinuxInodeRecord> {
        state
            .namespace_by_key
            .get(key)
            .and_then(|inode| state.namespace_by_inode.get(inode))
            .map(|item| item.inode_record().clone())
            .or_else(|| {
                state
                    .created_by_key
                    .get(key)
                    .and_then(|inode| state.created_by_inode.get(inode))
                    .map(|item| item.inode_record().clone())
            })
            .or_else(|| {
                state
                    .remote_by_key
                    .get(key)
                    .and_then(|inode| state.remote_by_inode.get(inode))
                    .map(|item| item.inode_record().clone())
            })
            .or_else(|| self.inner.readonly.inode_table().by_key(key).cloned())
    }

    pub(super) fn inode_for_key(&self, key: &CloudItemKey) -> Option<LinuxInode> {
        self.record_for_key(key).map(|record| record.inode())
    }

    pub(super) fn inode_for_key_in_state(
        &self,
        state: &WritableState,
        key: &CloudItemKey,
    ) -> Option<LinuxInode> {
        self.record_for_key_in_state(state, key)
            .map(|record| record.inode())
    }

    pub(super) fn key_for_inode_in_state(
        &self,
        state: &WritableState,
        inode: LinuxInode,
    ) -> Option<CloudItemKey> {
        state
            .namespace_by_inode
            .get(&inode)
            .map(|item| item.item().key().clone())
            .or_else(|| {
                state
                    .created_by_inode
                    .get(&inode)
                    .map(|item| item.item().key().clone())
            })
            .or_else(|| {
                state
                    .remote_by_inode
                    .get(&inode)
                    .map(|item| item.item().key().clone())
            })
            .or_else(|| {
                self.inner
                    .readonly
                    .inode_table()
                    .by_inode(inode)
                    .map(|record| record.key().clone())
            })
    }

    /// Releases one writable-directory snapshot handle.
    /// # Errors
    ///
    /// Returns an error when validation fails or an underlying backend, store, or platform
    /// operation fails.
    pub fn release_directory(&self, handle: LinuxDirectoryHandle) -> Result<()> {
        if lock(&self.inner.state)
            .directories
            .remove(&handle)
            .is_none()
        {
            return Err(LinuxCloudFilesError::StaleHandle);
        }
        Ok(())
    }
}
