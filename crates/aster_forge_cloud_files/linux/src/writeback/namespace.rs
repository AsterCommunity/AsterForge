//! Durable local namespace mutations: create, mkdir, rename, remove, and their recovery.

use aster_forge_cloud_files_core::{
    CloudFilesBackend, CloudItemId, CloudItemKey, CloudItemKind, DesiredMutation, MutationOrigin,
};

use super::{
    LinuxFileAccess, LinuxWritableEngine, LinuxWriteSession, LinuxWritebackStore, OpenFile,
    WritableState, lock,
};
use crate::{
    LinuxCloudFilesError, LinuxCreateDirectoryRequest, LinuxCreateFileAcceptance,
    LinuxCreateFileRequest, LinuxCreatedFile, LinuxFileHandle, LinuxInode, LinuxNamespaceItem,
    LinuxNamespaceOverlay, LinuxNamespaceTombstone, LinuxNode, LinuxRemoveRequest,
    LinuxRenameAcceptance, LinuxRenameDestination, LinuxRenameRequest, Result,
};

impl<B, S> LinuxWritableEngine<B, S>
where
    B: CloudFilesBackend + 'static,
    S: LinuxWritebackStore + 'static,
{
    /// Atomically accepts a durable regular-file create and returns its entry plus open handle.
    /// # Errors
    ///
    /// Returns an error when validation fails or an underlying backend, store, or platform
    /// operation fails.
    pub async fn create_file(
        &self,
        parent: LinuxInode,
        name: &str,
        mode: u32,
        umask: u32,
        access: LinuxFileAccess,
    ) -> Result<(LinuxNode, LinuxFileHandle)> {
        let namespace_store = self
            .inner
            .namespace_store
            .as_ref()
            .ok_or(LinuxCloudFilesError::NamespaceMutationNotConfigured)?;
        let parent_node = self.getattr(parent, None).await?;
        if parent_node.attributes().kind() != crate::LinuxNodeKind::Directory {
            return Err(LinuxCloudFilesError::NotDirectory);
        }
        let request = LinuxCreateFileRequest::new(
            parent_node.key().clone(),
            name,
            mode,
            umask,
            access,
            self.inner.session_generation,
        )?;
        let handle = lock(&self.inner.state).allocate()?;
        let acceptance = namespace_store.create_file(&request).await?;
        self.accept_created_file(&request, acceptance, handle)
    }

    /// Atomically accepts a durable directory create and exposes its stable inode.
    /// # Errors
    ///
    /// Returns an error when validation fails or an underlying backend, store, or platform
    /// operation fails.
    pub async fn create_directory(
        &self,
        parent: LinuxInode,
        name: &str,
        mode: u32,
        umask: u32,
    ) -> Result<LinuxNode> {
        let namespace_store = self
            .inner
            .namespace_store
            .as_ref()
            .ok_or(LinuxCloudFilesError::NamespaceMutationNotConfigured)?;
        let parent_node = self.getattr(parent, None).await?;
        if parent_node.attributes().kind() != crate::LinuxNodeKind::Directory {
            return Err(LinuxCloudFilesError::NotDirectory);
        }
        let request = LinuxCreateDirectoryRequest::new(
            parent_node.key().clone(),
            name,
            mode,
            umask,
            self.inner.session_generation,
        )?;
        let item = namespace_store.create_directory(&request).await?;
        self.accept_namespace_create(&request, item)
    }

    /// Atomically renames or moves one namespace entry while preserving stable identity.
    /// # Errors
    ///
    /// Returns an error when validation fails or an underlying backend, store, or platform
    /// operation fails.
    pub async fn rename(
        &self,
        parent: LinuxInode,
        name: &str,
        new_parent: LinuxInode,
        new_name: &str,
        no_replace: bool,
    ) -> Result<()> {
        crate::validate_linux_name(name)?;
        crate::validate_linux_name(new_name)?;
        if parent == new_parent && name == new_name {
            return Ok(());
        }
        let namespace_store = self
            .inner
            .namespace_store
            .as_ref()
            .ok_or(LinuxCloudFilesError::NamespaceMutationNotConfigured)?;
        let old_parent = self.getattr(parent, None).await?;
        let new_parent = self.getattr(new_parent, None).await?;
        if old_parent.attributes().kind() != crate::LinuxNodeKind::Directory
            || new_parent.attributes().kind() != crate::LinuxNodeKind::Directory
        {
            return Err(LinuxCloudFilesError::NotDirectory);
        }
        let source = self.lookup(parent, name).await?;
        let destination = match self.lookup(new_parent.attributes().inode(), new_name).await {
            Ok(node) => Some(LinuxRenameDestination::new(
                node.key().clone(),
                node.generation(),
                node.attributes().kind(),
            )),
            Err(error) if error.error_code() == crate::LinuxErrorCode::NotFound => None,
            Err(error) => return Err(error),
        };
        let request = LinuxRenameRequest::new(
            source.key().clone(),
            source.generation(),
            source.attributes().kind(),
            old_parent.key().clone(),
            name,
            new_parent.key().clone(),
            new_name,
            destination,
            no_replace,
            self.inner.session_generation,
        )?;
        let acceptance = namespace_store.rename(&request).await?;
        self.accept_rename(&request, acceptance)
    }

    /// Atomically accepts unlink or rmdir and hides the durable tombstone from new lookups.
    /// # Errors
    ///
    /// Returns an error when validation fails or an underlying backend, store, or platform
    /// operation fails.
    pub async fn remove(
        &self,
        parent: LinuxInode,
        name: &str,
        expected_kind: crate::LinuxNodeKind,
    ) -> Result<()> {
        let namespace_store = self
            .inner
            .namespace_store
            .as_ref()
            .ok_or(LinuxCloudFilesError::NamespaceMutationNotConfigured)?;
        let parent_node = self.getattr(parent, None).await?;
        if parent_node.attributes().kind() != crate::LinuxNodeKind::Directory {
            return Err(LinuxCloudFilesError::NotDirectory);
        }
        let child = self.lookup(parent, name).await?;
        if child.attributes().kind() != expected_kind {
            return Err(match expected_kind {
                crate::LinuxNodeKind::File => LinuxCloudFilesError::NotFile,
                crate::LinuxNodeKind::Directory => LinuxCloudFilesError::NotDirectory,
            });
        }
        let request = LinuxRemoveRequest::new(
            child.key().clone(),
            child.generation(),
            parent_node.key().clone(),
            name,
            expected_kind,
            self.inner.session_generation,
        )?;
        let tombstone = namespace_store.remove(&request).await?;
        self.accept_remove(&request, tombstone)
    }

    fn accept_created_file(
        &self,
        request: &LinuxCreateFileRequest,
        acceptance: LinuxCreateFileAcceptance,
        handle: LinuxFileHandle,
    ) -> Result<(LinuxNode, LinuxFileHandle)> {
        let (created, session) = acceptance.into_parts();
        self.validate_created_file(&created, Some(request))?;
        self.validate_created_session(&created, &session)?;
        let node = self
            .inner
            .readonly
            .node_from_item_and_record(created.item(), created.inode_record())?;
        let inode = created.inode_record().inode();
        let key = created.item().key().clone();
        let name_key = (
            request.parent_key().item_id().clone(),
            request.name().to_owned(),
        );
        let mut state = lock(&self.inner.state);
        self.ensure_created_file_is_unique(&state, &created, &name_key)?;
        if state.files.values().any(|opened| match opened {
            OpenFile::Writeback {
                session: opened_session,
                ..
            } => opened_session == session.id(),
        }) {
            return Err(LinuxCloudFilesError::InvalidBackendResponse {
                reason: "namespace store reused an active write session identity",
            });
        }
        state.tombstones_by_name.remove(&name_key);
        state.remote_tombstones_by_name.remove(&name_key);
        state.created_by_key.insert(key, inode);
        state.created_by_name.insert(name_key, inode);
        state.created_by_inode.insert(inode, created);
        state.files.insert(
            handle,
            OpenFile::Writeback {
                inode,
                access: request.access(),
                session: session.id().clone(),
                size: 0,
                generation: None,
            },
        );
        Ok((node, handle))
    }

    fn accept_namespace_create(
        &self,
        request: &LinuxCreateDirectoryRequest,
        item: LinuxNamespaceItem,
    ) -> Result<LinuxNode> {
        self.validate_namespace_create(request, &item)?;
        let node = self
            .inner
            .readonly
            .node_from_item_and_record(item.item(), item.inode_record())?;
        let name_key = (
            request.parent_key().item_id().clone(),
            request.name().to_owned(),
        );
        let mut state = lock(&self.inner.state);
        self.ensure_namespace_item_is_unique(&state, &item, &name_key, None)?;
        let inode = item.inode_record().inode();
        state.tombstones_by_name.remove(&name_key);
        state.remote_tombstones_by_name.remove(&name_key);
        state
            .namespace_by_key
            .insert(item.item().key().clone(), inode);
        state.namespace_by_name.insert(name_key, inode);
        state.namespace_by_inode.insert(inode, item);
        Ok(node)
    }

    fn accept_rename(
        &self,
        request: &LinuxRenameRequest,
        acceptance: LinuxRenameAcceptance,
    ) -> Result<()> {
        let (item, source, replaced) = acceptance.into_parts();
        self.validate_rename_acceptance(request, &item, &source, replaced.as_ref())?;
        let new_name_key = (
            request.new_parent_key().item_id().clone(),
            request.new_name().to_owned(),
        );
        let old_name_key = (
            request.old_parent_key().item_id().clone(),
            request.old_name().to_owned(),
        );
        let inode = item.inode_record().inode();
        let mut state = lock(&self.inner.state);
        self.ensure_namespace_item_is_unique(&state, &item, &new_name_key, Some(request.key()))?;
        state.namespace_by_name.remove(&old_name_key);
        state.created_by_name.remove(&old_name_key);
        state.tombstones_by_name.insert(old_name_key, source);
        if let Some(replaced) = replaced {
            let replaced_name_key = (
                replaced.parent_key().item_id().clone(),
                replaced.name().to_owned(),
            );
            if let Some(replaced_inode) = state
                .namespace_by_key
                .remove(replaced.key())
                .or_else(|| state.created_by_key.remove(replaced.key()))
                .or_else(|| {
                    self.inner
                        .readonly
                        .inode_table()
                        .by_key(replaced.key())
                        .map(crate::LinuxInodeRecord::inode)
                })
            {
                state.namespace_by_inode.remove(&replaced_inode);
                state.created_by_name.remove(&replaced_name_key);
            }
            state.deleted_keys.insert(replaced.key().clone());
            state.tombstones_by_name.insert(replaced_name_key, replaced);
        }
        state.deleted_keys.remove(request.key());
        state.tombstones_by_name.remove(&new_name_key);
        state.remote_tombstones_by_name.remove(&new_name_key);
        state.namespace_by_key.insert(request.key().clone(), inode);
        state.namespace_by_name.insert(new_name_key.clone(), inode);
        state.namespace_by_inode.insert(inode, item);
        if state.created_by_key.contains_key(request.key()) {
            state.created_by_name.insert(new_name_key, inode);
        }
        Ok(())
    }

    fn accept_remove(
        &self,
        request: &LinuxRemoveRequest,
        tombstone: LinuxNamespaceTombstone,
    ) -> Result<()> {
        Self::validate_remove_acceptance(request, &tombstone)?;
        let name_key = (
            request.parent_key().item_id().clone(),
            request.name().to_owned(),
        );
        let mut state = lock(&self.inner.state);
        if let Some(inode) = state
            .namespace_by_key
            .remove(request.key())
            .or_else(|| state.created_by_key.get(request.key()).copied())
        {
            state.namespace_by_inode.remove(&inode);
        }
        state.namespace_by_name.remove(&name_key);
        state.created_by_name.remove(&name_key);
        state.deleted_keys.insert(request.key().clone());
        state.tombstones_by_name.insert(name_key, tombstone);
        Ok(())
    }

    fn validate_namespace_create(
        &self,
        request: &LinuxCreateDirectoryRequest,
        item: &LinuxNamespaceItem,
    ) -> Result<()> {
        self.validate_namespace_item(item)?;
        let DesiredMutation::Create {
            scope,
            parent_id,
            name,
            kind,
        } = item.mutation_intent().desired()
        else {
            return Err(LinuxCloudFilesError::InvalidBackendResponse {
                reason: "directory create did not persist a create mutation",
            });
        };
        if item.item().kind() != CloudItemKind::Directory
            || item.item().content().is_some()
            || item.item().parent_id() != Some(request.parent_key().item_id())
            || item.item().name() != request.name()
            || scope != request.parent_key().scope()
            || parent_id != request.parent_key().item_id()
            || name != request.name()
            || *kind != CloudItemKind::Directory
            || item.mutation_intent().session_generation() != request.session_generation()
        {
            return Err(LinuxCloudFilesError::InvalidBackendResponse {
                reason: "directory create acceptance did not match the native request",
            });
        }
        Ok(())
    }

    fn validate_rename_acceptance(
        &self,
        request: &LinuxRenameRequest,
        item: &LinuxNamespaceItem,
        source: &LinuxNamespaceTombstone,
        replaced: Option<&LinuxNamespaceTombstone>,
    ) -> Result<()> {
        self.validate_namespace_item(item)?;
        let DesiredMutation::ModifyMetadata {
            key,
            parent_id,
            name,
        } = item.mutation_intent().desired()
        else {
            return Err(LinuxCloudFilesError::InvalidBackendResponse {
                reason: "rename did not persist a metadata mutation",
            });
        };
        let expected_kind = match request.kind() {
            crate::LinuxNodeKind::File => CloudItemKind::File,
            crate::LinuxNodeKind::Directory => CloudItemKind::Directory,
        };
        if item.item().key() != request.key()
            || item.inode_record().key() != request.key()
            || item.inode_record().generation() != request.inode_generation()
            || item.item().kind() != expected_kind
            || item.item().parent_id() != Some(request.new_parent_key().item_id())
            || item.item().name() != request.new_name()
            || key != request.key()
            || parent_id.as_ref() != Some(request.new_parent_key().item_id())
            || name.as_deref() != Some(request.new_name())
            || item.mutation_intent().origin() != MutationOrigin::PlatformCommand
            || item.mutation_intent().session_generation() != request.session_generation()
            || source.key() != request.key()
            || source.inode_generation() != request.inode_generation()
            || source.parent_key() != request.old_parent_key()
            || source.name() != request.old_name()
            || source.kind() != request.kind()
            || source.mutation_intent().operation_id() != item.mutation_intent().operation_id()
        {
            return Err(LinuxCloudFilesError::InvalidBackendResponse {
                reason: "rename acceptance substituted namespace identity or intent",
            });
        }
        match (request.destination(), replaced) {
            (None, None) => {}
            (Some(_), _) if request.no_replace() => {
                return Err(LinuxCloudFilesError::InvalidBackendResponse {
                    reason: "no-replace rename accepted an existing destination",
                });
            }
            (Some(destination), Some(replaced))
                if replaced.key() == destination.key()
                    && replaced.inode_generation() == destination.inode_generation()
                    && replaced.kind() == destination.kind()
                    && replaced.parent_key() == request.new_parent_key()
                    && replaced.name() == request.new_name() => {}
            _ => {
                return Err(LinuxCloudFilesError::InvalidBackendResponse {
                    reason: "rename replacement tombstone did not match the destination",
                });
            }
        }
        Ok(())
    }

    fn validate_remove_acceptance(
        request: &LinuxRemoveRequest,
        tombstone: &LinuxNamespaceTombstone,
    ) -> Result<()> {
        let intent = tombstone.mutation_intent();
        if tombstone.key() != request.key()
            || tombstone.inode_generation() != request.inode_generation()
            || tombstone.parent_key() != request.parent_key()
            || tombstone.name() != request.name()
            || tombstone.kind() != request.kind()
            || intent.origin() != MutationOrigin::PlatformCommand
            || intent.session_generation() != request.session_generation()
            || !matches!(intent.desired(), DesiredMutation::Delete { key } if key == request.key())
        {
            return Err(LinuxCloudFilesError::InvalidBackendResponse {
                reason: "remove acceptance substituted namespace identity or intent",
            });
        }
        Ok(())
    }

    #[expect(
        clippy::map_err_ignore,
        reason = "the reason names the backend contract the response broke; the core validation \
                  error is not kept"
    )]
    fn validate_namespace_item(&self, item: &LinuxNamespaceItem) -> Result<()> {
        item.mutation_intent()
            .validate_for_persistence()
            .map_err(|_| LinuxCloudFilesError::InvalidBackendResponse {
                reason: "namespace item returned an invalid mutation intent",
            })?;
        if item.item().is_root()
            || item.item().key() != item.inode_record().key()
            || item.inode_record().inode() == crate::LINUX_ROOT_INODE
            || item.item().key().scope() != self.inner.readonly.inode_table().scope()
            || item.mutation_intent().session_generation() > self.inner.session_generation
        {
            return Err(LinuxCloudFilesError::InvalidBackendResponse {
                reason: "namespace item returned an invalid stable mapping",
            });
        }
        crate::validate_linux_name(item.item().name())?;
        Ok(())
    }

    fn ensure_namespace_item_is_unique(
        &self,
        state: &WritableState,
        item: &LinuxNamespaceItem,
        name_key: &(CloudItemId, String),
        replacing_key: Option<&CloudItemKey>,
    ) -> Result<()> {
        let record = item.inode_record();
        let static_key_conflict = self
            .inner
            .readonly
            .inode_table()
            .by_key(item.item().key())
            .is_some_and(|existing| replacing_key != Some(existing.key()));
        let static_inode_conflict = self
            .inner
            .readonly
            .inode_table()
            .by_inode(record.inode())
            .is_some_and(|existing| replacing_key != Some(existing.key()));
        let dynamic_key_conflict = state
            .namespace_by_key
            .get(item.item().key())
            .is_some_and(|_| replacing_key != Some(item.item().key()));
        let dynamic_inode_conflict = state
            .namespace_by_inode
            .get(&record.inode())
            .is_some_and(|existing| replacing_key != Some(existing.item().key()));
        let name_conflict = state
            .namespace_by_name
            .get(name_key)
            .or_else(|| state.created_by_name.get(name_key))
            .is_some_and(|inode| *inode != record.inode());
        if static_key_conflict
            || static_inode_conflict
            || dynamic_key_conflict
            || dynamic_inode_conflict
            || name_conflict
        {
            return Err(LinuxCloudFilesError::InvalidBackendResponse {
                reason: "namespace store returned a duplicate key, inode, or parent/name mapping",
            });
        }
        Ok(())
    }

    fn validate_created_session(
        &self,
        created: &LinuxCreatedFile,
        session: &LinuxWriteSession,
    ) -> Result<()> {
        if session.key() != created.item().key() {
            return Err(LinuxCloudFilesError::InvalidBackendResponse {
                reason: "create staging session returned a different stable item identity",
            });
        }
        if session.size() != 0 || session.snapshot().is_some() {
            return Err(LinuxCloudFilesError::InvalidBackendResponse {
                reason: "create staging session was not a clean empty file",
            });
        }
        if session.session_generation() != self.inner.session_generation {
            return Err(LinuxCloudFilesError::InvalidBackendResponse {
                reason: "create staging session used another mount generation",
            });
        }
        Ok(())
    }

    #[expect(
        clippy::map_err_ignore,
        reason = "the reason names the backend contract the response broke; the core validation \
                  error is not kept"
    )]
    fn validate_created_file(
        &self,
        created: &LinuxCreatedFile,
        request: Option<&LinuxCreateFileRequest>,
    ) -> Result<()> {
        let item = created.item();
        let record = created.inode_record();
        let intent = created.mutation_intent();
        intent.validate_for_persistence().map_err(|_| {
            LinuxCloudFilesError::InvalidBackendResponse {
                reason: "namespace store returned an invalid durable mutation intent",
            }
        })?;
        if item.kind() != CloudItemKind::File || item.is_root() {
            return Err(LinuxCloudFilesError::InvalidBackendResponse {
                reason: "namespace store create did not return a non-root regular file",
            });
        }
        if item.content().is_none_or(|content| content.size() != 0) {
            return Err(LinuxCloudFilesError::InvalidBackendResponse {
                reason: "namespace store create did not return empty file metadata",
            });
        }
        if record.key() != item.key() || record.inode() == crate::LINUX_ROOT_INODE {
            return Err(LinuxCloudFilesError::InvalidBackendResponse {
                reason: "namespace store inode allocation did not match the created item",
            });
        }
        if item.key().scope() != self.inner.readonly.inode_table().scope() {
            return Err(LinuxCloudFilesError::ScopeMismatch);
        }
        let DesiredMutation::Create {
            scope,
            parent_id,
            name,
            kind,
        } = intent.desired()
        else {
            return Err(LinuxCloudFilesError::InvalidBackendResponse {
                reason: "namespace store did not persist a create mutation intent",
            });
        };
        if intent.origin() != MutationOrigin::PlatformCommand
            || scope != item.key().scope()
            || item.parent_id() != Some(parent_id)
            || item.name() != name
            || *kind != CloudItemKind::File
        {
            return Err(LinuxCloudFilesError::InvalidBackendResponse {
                reason: "namespace store mutation intent did not match the created file",
            });
        }
        if intent.session_generation() > self.inner.session_generation {
            return Err(LinuxCloudFilesError::InvalidBackendResponse {
                reason: "recovered create intent came from a future mount generation",
            });
        }
        if let Some(request) = request
            && (request.parent_key().scope() != scope
                || request.parent_key().item_id() != parent_id
                || request.name() != name
                || request.session_generation() != intent.session_generation())
        {
            return Err(LinuxCloudFilesError::InvalidBackendResponse {
                reason: "namespace store create acceptance did not match the native request",
            });
        }
        crate::validate_linux_name(item.name())?;
        Ok(())
    }

    fn ensure_created_file_is_unique(
        &self,
        state: &WritableState,
        created: &LinuxCreatedFile,
        name_key: &(CloudItemId, String),
    ) -> Result<()> {
        let record = created.inode_record();
        if self
            .inner
            .readonly
            .inode_table()
            .by_key(created.item().key())
            .is_some()
            || self
                .inner
                .readonly
                .inode_table()
                .by_inode(record.inode())
                .is_some()
            || state.created_by_key.contains_key(created.item().key())
            || state.created_by_inode.contains_key(&record.inode())
            || state.created_by_name.contains_key(name_key)
        {
            return Err(LinuxCloudFilesError::InvalidBackendResponse {
                reason: "namespace store returned a duplicate key, inode, or parent/name mapping",
            });
        }
        Ok(())
    }

    pub(super) async fn restore_created_files(&self, created: Vec<LinuxCreatedFile>) -> Result<()> {
        for created in created {
            self.validate_created_file(&created, None)?;
            let parent_id = created
                .item()
                .parent_id()
                .ok_or(LinuxCloudFilesError::InvalidBackendResponse {
                    reason: "recovered create omitted its parent identity",
                })?
                .clone();
            let parent_key =
                CloudItemKey::new(created.item().key().scope().clone(), parent_id.clone());
            let parent_inode = self.inode_for_key(&parent_key).ok_or(
                LinuxCloudFilesError::InvalidBackendResponse {
                    reason: "recovered create parent omitted a restored inode record",
                },
            )?;
            let parent = self.getattr(parent_inode, None).await?;
            if parent.attributes().kind() != crate::LinuxNodeKind::Directory {
                return Err(LinuxCloudFilesError::InvalidBackendResponse {
                    reason: "recovered create parent was not a directory",
                });
            }
            let mut state = lock(&self.inner.state);
            let name_key = state
                .namespace_by_key
                .get(created.item().key())
                .and_then(|inode| state.namespace_by_inode.get(inode))
                .and_then(|item| {
                    item.item().parent_id().map(|current_parent| {
                        (current_parent.clone(), item.item().name().to_owned())
                    })
                })
                .unwrap_or_else(|| (parent_id, created.item().name().to_owned()));
            self.ensure_created_file_is_unique(&state, &created, &name_key)?;
            let inode = created.inode_record().inode();
            state
                .created_by_key
                .insert(created.item().key().clone(), inode);
            state.created_by_name.insert(name_key, inode);
            state.created_by_inode.insert(inode, created);
        }
        Ok(())
    }

    pub(super) fn restore_namespace_overlay(&self, overlay: LinuxNamespaceOverlay) -> Result<()> {
        let (items, tombstones) = overlay.into_parts();
        for item in items {
            self.validate_namespace_item(&item)?;
            let parent_id = item
                .item()
                .parent_id()
                .ok_or(LinuxCloudFilesError::InvalidBackendResponse {
                    reason: "restored namespace item omitted its parent identity",
                })?
                .clone();
            let name_key = (parent_id, item.item().name().to_owned());
            let mut state = lock(&self.inner.state);
            self.ensure_namespace_item_is_unique(&state, &item, &name_key, None)?;
            let inode = item.inode_record().inode();
            state
                .namespace_by_key
                .insert(item.item().key().clone(), inode);
            state.namespace_by_name.insert(name_key, inode);
            state.namespace_by_inode.insert(inode, item);
        }
        for tombstone in tombstones {
            if tombstone.key().scope() != self.inner.readonly.inode_table().scope()
                || tombstone.parent_key().scope() != self.inner.readonly.inode_table().scope()
                || tombstone.mutation_intent().session_generation() > self.inner.session_generation
            {
                return Err(LinuxCloudFilesError::InvalidBackendResponse {
                    reason: "restored namespace tombstone escaped the active scope or generation",
                });
            }
            let name_key = (
                tombstone.parent_key().item_id().clone(),
                tombstone.name().to_owned(),
            );
            let mut state = lock(&self.inner.state);
            let has_current_item = state.namespace_by_key.contains_key(tombstone.key());
            if matches!(
                tombstone.mutation_intent().desired(),
                DesiredMutation::Delete { key } if key == tombstone.key()
            ) || !has_current_item
                && tombstone.mutation_intent().desired().existing_item_key()
                    != Some(tombstone.key())
            {
                state.deleted_keys.insert(tombstone.key().clone());
            }
            if state
                .tombstones_by_name
                .insert(name_key, tombstone)
                .is_some()
            {
                return Err(LinuxCloudFilesError::InvalidBackendResponse {
                    reason: "restored namespace overlay contained duplicate tombstones",
                });
            }
        }
        Ok(())
    }
}
