//! Durable remote namespace changes applied to the writable overlay.

use aster_forge_cloud_files_core::{CloudFilesBackend, CloudItemKey};

use super::{LinuxWritableEngine, LinuxWritebackStore, WritableState, lock};
use crate::{
    LinuxCloudFilesError, LinuxInode, LinuxInvalidation, LinuxNode, LinuxRemoteChange,
    LinuxRemoteDelete, LinuxRemoteEntry, LinuxRemoteLocation, Result,
};

impl<B, S> LinuxWritableEngine<B, S>
where
    B: CloudFilesBackend + 'static,
    S: LinuxWritebackStore + 'static,
{
    /// Restores product-persisted remote entries before the mount is exposed to the kernel.
    /// # Errors
    ///
    /// Returns an error when validation fails or an underlying backend, store, or platform
    /// operation fails.
    pub async fn restore_remote_overlay(
        &self,
        entries: impl IntoIterator<Item = LinuxRemoteEntry>,
    ) -> Result<()> {
        for entry in entries {
            self.apply_remote_change(LinuxRemoteChange::Upsert(crate::LinuxRemoteUpsert::new(
                entry, None, None,
            )))
            .await?;
        }
        Ok(())
    }

    /// Applies one already-durable remote namespace transition and returns kernel invalidations.
    /// # Errors
    ///
    /// Returns an error when validation fails or an underlying backend, store, or platform
    /// operation fails.
    pub async fn apply_remote_change(
        &self,
        change: LinuxRemoteChange,
    ) -> Result<Vec<LinuxInvalidation>> {
        match change {
            LinuxRemoteChange::Upsert(upsert) => {
                let (entry, previous, replaced) = upsert.into_parts();
                self.apply_remote_upsert(entry, previous, replaced).await
            }
            LinuxRemoteChange::Delete(deleted) => self.apply_remote_delete(deleted).await,
        }
    }

    fn validate_remote_entry(&self, state: &WritableState, entry: &LinuxRemoteEntry) -> Result<()> {
        if entry.item().key() != entry.inode_record().key()
            || entry.item().key().scope() != self.inner.readonly.inode_table().scope()
            || entry.item().is_root()
            || entry.inode_record().inode() == crate::LINUX_ROOT_INODE
        {
            return Err(LinuxCloudFilesError::InvalidBackendResponse {
                reason: "remote overlay entry violated scope, identity, or root boundaries",
            });
        }
        self.inner
            .readonly
            .node_from_item_and_record(entry.item(), entry.inode_record())?;
        if let Some(existing_key) = self.key_for_inode_in_state(state, entry.inode_record().inode())
            && existing_key != *entry.item().key()
        {
            return Err(LinuxCloudFilesError::InvalidBackendResponse {
                reason: "remote overlay reused an inode assigned to another stable item",
            });
        }
        if let Some(existing) = self.record_for_key_in_state(state, entry.item().key())
            && existing != *entry.inode_record()
        {
            return Err(LinuxCloudFilesError::InvalidBackendResponse {
                reason: "remote overlay changed a stable item inode or generation",
            });
        }
        Ok(())
    }

    fn validate_remote_delete(
        &self,
        state: &WritableState,
        deleted: &LinuxRemoteDelete,
    ) -> Result<()> {
        if deleted.key() != deleted.inode_record().key()
            || deleted.key().scope() != self.inner.readonly.inode_table().scope()
            || deleted.parent_key().scope() != self.inner.readonly.inode_table().scope()
            || self.record_for_key_in_state(state, deleted.key()).as_ref()
                != Some(deleted.inode_record())
        {
            return Err(LinuxCloudFilesError::InvalidBackendResponse {
                reason: "remote deletion substituted scope, stable identity, or inode generation",
            });
        }
        Ok(())
    }

    async fn lookup_remote_validation_target(
        &self,
        parent: LinuxInode,
        name: &str,
    ) -> Result<Option<LinuxNode>> {
        match self.lookup(parent, name).await {
            Ok(node) => Ok(Some(node)),
            Err(error) if error.error_code() == crate::LinuxErrorCode::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "the remote upsert applies one atomic namespace transition with all identity and replacement checks visible"
    )]
    async fn apply_remote_upsert(
        &self,
        entry: LinuxRemoteEntry,
        previous: Option<LinuxRemoteLocation>,
        replaced: Option<LinuxRemoteDelete>,
    ) -> Result<Vec<LinuxInvalidation>> {
        let key = entry.item().key().clone();
        let inode = entry.inode_record().inode();
        let parent_id = entry
            .item()
            .parent_id()
            .ok_or(LinuxCloudFilesError::InvalidBackendResponse {
                reason: "remote overlay item omitted its parent",
            })?
            .clone();
        let parent_key = CloudItemKey::new(key.scope().clone(), parent_id.clone());
        let parent = self
            .inode_for_key(&parent_key)
            .ok_or(LinuxCloudFilesError::MissingInodeRecord)?;
        let target = self
            .lookup_remote_validation_target(parent, entry.item().name())
            .await?;
        match (target.as_ref(), replaced.as_ref()) {
            (Some(existing), None) if existing.key() != &key => {
                return Err(LinuxCloudFilesError::InvalidBackendResponse {
                    reason: "remote upsert omitted the item replaced at its destination",
                });
            }
            (Some(existing), Some(replaced))
                if existing.key() == replaced.key()
                    && existing.attributes().inode() == replaced.inode_record().inode()
                    && existing.generation() == replaced.inode_record().generation()
                    && existing.attributes().kind() == replaced.kind()
                    && replaced.parent_key() == &parent_key
                    && replaced.name() == entry.item().name() => {}
            (None | Some(_), None) => {}
            _ => {
                return Err(LinuxCloudFilesError::InvalidBackendResponse {
                    reason: "remote upsert replacement did not match its current destination",
                });
            }
        }

        let previous_node = if let Some(location) = previous.as_ref() {
            if location.parent_key().scope() != key.scope() {
                return Err(LinuxCloudFilesError::InvalidBackendResponse {
                    reason: "remote upsert previous location escaped the active scope",
                });
            }
            let previous_parent = self
                .inode_for_key(location.parent_key())
                .ok_or(LinuxCloudFilesError::MissingInodeRecord)?;
            let node = self
                .lookup_remote_validation_target(previous_parent, location.name())
                .await?
                .ok_or(LinuxCloudFilesError::InvalidBackendResponse {
                    reason: "remote upsert previous location did not exist",
                })?;
            if node.key() != &key || node.attributes().inode() != inode {
                return Err(LinuxCloudFilesError::InvalidBackendResponse {
                    reason: "remote upsert previous location named another stable item",
                });
            }
            Some((previous_parent, node))
        } else {
            None
        };

        // All in-memory validation and every secondary-index update share one critical section.
        // Backend lookups above establish immutable product facts; the lock makes local and remote
        // overlay transitions linearizable with respect to those facts.
        let name_key = (parent_id, entry.item().name().to_owned());
        let mut state = lock(&self.inner.state);
        self.validate_remote_entry(&state, &entry)?;
        if state.namespace_by_key.contains_key(&key)
            || state.created_by_key.contains_key(&key)
            || state.deleted_keys.contains(&key)
            || state.tombstones_by_name.contains_key(&name_key)
        {
            return Err(LinuxCloudFilesError::InvalidBackendResponse {
                reason: "remote change collided with a pending local namespace mutation",
            });
        }
        if let Some(replaced) = replaced.as_ref() {
            self.validate_remote_delete(&state, replaced)?;
            if replaced.key() == &key {
                return Err(LinuxCloudFilesError::InvalidBackendResponse {
                    reason: "remote upsert replaced its own stable identity",
                });
            }
        }

        for candidate in [
            state.namespace_by_name.get(&name_key),
            state.created_by_name.get(&name_key),
        ]
        .into_iter()
        .flatten()
        {
            if self.key_for_inode_in_state(&state, *candidate).as_ref() != Some(&key) {
                return Err(LinuxCloudFilesError::InvalidBackendResponse {
                    reason: "remote change destination collided with a local namespace mutation",
                });
            }
        }
        if let Some(existing_inode) = state.remote_by_name.get(&name_key)
            && self
                .key_for_inode_in_state(&state, *existing_inode)
                .as_ref()
                != Some(&key)
            && replaced.as_ref().map(LinuxRemoteDelete::key)
                != self
                    .key_for_inode_in_state(&state, *existing_inode)
                    .as_ref()
        {
            return Err(LinuxCloudFilesError::InvalidBackendResponse {
                reason: "remote upsert did not identify the current destination replacement",
            });
        }

        if let Some(current_inode) = state.remote_by_key.get(&key)
            && let Some(current) = state.remote_by_inode.get(current_inode)
        {
            let current_parent =
                current
                    .item()
                    .parent_id()
                    .ok_or(LinuxCloudFilesError::InvalidBackendResponse {
                        reason: "current remote overlay item omitted its parent",
                    })?;
            let current_location = (current_parent, current.item().name());
            match previous.as_ref() {
                Some(location)
                    if current_location == (location.parent_key().item_id(), location.name()) => {}
                None if current_location == (&name_key.0, name_key.1.as_str()) => {}
                _ => {
                    return Err(LinuxCloudFilesError::InvalidBackendResponse {
                        reason: "remote upsert previous location was not the current location",
                    });
                }
            }
        }

        let mut invalidations = Vec::new();
        if let Some((previous_parent, _)) = previous_node {
            let location =
                previous
                    .as_ref()
                    .ok_or(LinuxCloudFilesError::InvalidBackendResponse {
                        reason: "validated previous location disappeared",
                    })?;
            invalidations.push(LinuxInvalidation::Entry {
                parent: previous_parent,
                name: location.name().to_owned(),
            });
        }
        if let Some(replaced) = replaced.as_ref() {
            let replaced_parent = self
                .inode_for_key_in_state(&state, replaced.parent_key())
                .ok_or(LinuxCloudFilesError::MissingInodeRecord)?;
            invalidations.push(LinuxInvalidation::Delete {
                parent: replaced_parent,
                child: replaced.inode_record().inode(),
                name: replaced.name().to_owned(),
            });
        }
        invalidations.push(LinuxInvalidation::Entry {
            parent,
            name: entry.item().name().to_owned(),
        });
        invalidations.push(LinuxInvalidation::Inode { inode });

        if let Some(location) = previous {
            let old_name = (
                location.parent_key().item_id().clone(),
                location.name().to_owned(),
            );
            state.remote_by_name.remove(&old_name);
            state.remote_tombstones_by_name.insert(old_name, ());
        }
        if let Some(replaced) = replaced {
            let replaced_name = (
                replaced.parent_key().item_id().clone(),
                replaced.name().to_owned(),
            );
            if let Some(replaced_inode) = state.remote_by_key.remove(replaced.key()) {
                state.remote_by_inode.remove(&replaced_inode);
            }
            state.remote_by_name.remove(&replaced_name);
            state.remote_tombstones_by_name.insert(replaced_name, ());
            state.remote_deleted_keys.insert(replaced.key().clone());
            state
                .remote_deleted_inodes
                .insert(replaced.inode_record().inode());
        }
        state.remote_tombstones_by_name.remove(&name_key);
        state.remote_deleted_keys.remove(&key);
        state.remote_deleted_inodes.remove(&inode);
        state.remote_by_key.insert(key, inode);
        state.remote_by_name.insert(name_key, inode);
        state.remote_by_inode.insert(inode, entry);
        Ok(invalidations)
    }

    async fn apply_remote_delete(
        &self,
        deleted: LinuxRemoteDelete,
    ) -> Result<Vec<LinuxInvalidation>> {
        let parent = self
            .inode_for_key(deleted.parent_key())
            .ok_or(LinuxCloudFilesError::MissingInodeRecord)?;
        let current = self
            .lookup_remote_validation_target(parent, deleted.name())
            .await?
            .ok_or(LinuxCloudFilesError::InvalidBackendResponse {
                reason: "remote deletion location did not exist",
            })?;
        if current.key() != deleted.key()
            || current.attributes().inode() != deleted.inode_record().inode()
            || current.generation() != deleted.inode_record().generation()
            || current.attributes().kind() != deleted.kind()
        {
            return Err(LinuxCloudFilesError::InvalidBackendResponse {
                reason: "remote deletion did not match the current namespace entry",
            });
        }
        let inode = deleted.inode_record().inode();
        let name_key = (
            deleted.parent_key().item_id().clone(),
            deleted.name().to_owned(),
        );
        let mut state = lock(&self.inner.state);
        self.validate_remote_delete(&state, &deleted)?;
        if state.namespace_by_key.contains_key(deleted.key())
            || state.created_by_key.contains_key(deleted.key())
            || state.deleted_keys.contains(deleted.key())
            || state.tombstones_by_name.contains_key(&name_key)
        {
            return Err(LinuxCloudFilesError::InvalidBackendResponse {
                reason: "remote deletion collided with a pending local namespace mutation",
            });
        }
        if let Some(current_inode) = state.remote_by_name.get(&name_key)
            && *current_inode != inode
        {
            return Err(LinuxCloudFilesError::InvalidBackendResponse {
                reason: "remote deletion location changed before commit",
            });
        }
        state.remote_by_key.remove(deleted.key());
        state.remote_by_inode.remove(&inode);
        state.remote_by_name.remove(&name_key);
        state.remote_tombstones_by_name.insert(name_key, ());
        state.remote_deleted_keys.insert(deleted.key().clone());
        state.remote_deleted_inodes.insert(inode);
        Ok(vec![LinuxInvalidation::Delete {
            parent,
            child: inode,
            name: deleted.name().to_owned(),
        }])
    }
}
