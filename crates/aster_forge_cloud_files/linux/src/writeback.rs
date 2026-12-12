//! Durable local-write staging for the Linux FUSE adapter.

use std::{
    collections::{HashMap, HashSet},
    fmt,
    sync::{Arc, Mutex, MutexGuard},
};

use aster_forge_cloud_files_core::{
    CloudFilesBackend, CloudItemId, CloudItemKey, CloudScope, ContentRevision,
    LocalContentGeneration, LocalContentSnapshot, SessionGeneration, StoreResult,
};
use async_trait::async_trait;
use bytes::Bytes;

use crate::{
    LinuxCloudFilesError, LinuxCreatedFile, LinuxDirectoryHandle, LinuxDirectorySnapshot,
    LinuxFileHandle, LinuxInode, LinuxNamespaceItem, LinuxNamespaceMutationStore,
    LinuxNamespaceOverlay, LinuxNamespaceTombstone, LinuxReadOnlyEngine, LinuxRemoteEntry, Result,
};

mod file;
mod lookup;
mod namespace;
mod remote;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[cfg(test)]
mod tests {
    use super::WritableState;
    use crate::LinuxCloudFilesError;

    #[test]
    fn writable_handle_allocator_reports_u64_exhaustion() {
        let mut state = WritableState {
            next: u64::MAX,
            ..WritableState::default()
        };
        assert!(matches!(
            state.allocate(),
            Err(LinuxCloudFilesError::HandleExhausted)
        ));
        assert!(matches!(
            state.allocate_directory(),
            Err(LinuxCloudFilesError::HandleExhausted)
        ));
    }
}

/// Access requested for one opened Linux file handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinuxFileAccess {
    /// The handle reads the revision-bound remote snapshot only.
    Read,
    /// The handle writes durable local generations and does not permit reads.
    Write,
    /// The handle reads and writes the durable local staging session.
    ReadWrite,
}

impl LinuxFileAccess {
    const fn readable(self) -> bool {
        matches!(self, Self::Read | Self::ReadWrite)
    }

    const fn writable(self) -> bool {
        matches!(self, Self::Write | Self::ReadWrite)
    }
}

/// Opaque product-owned identity of one durable local write session.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct LinuxWriteSessionId(String);

impl LinuxWriteSessionId {
    /// Creates a non-empty session identity and preserves it exactly.
    /// # Errors
    ///
    /// Returns an error when validation fails or an underlying backend, store, or platform
    /// operation fails.
    pub fn new(value: impl Into<String>) -> Result<Self> {
        let value = value.into();
        if value.is_empty() {
            return Err(LinuxCloudFilesError::InvalidConfiguration {
                reason: "write session id must not be empty",
            });
        }
        Ok(Self(value))
    }

    /// Returns the opaque session identity.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for LinuxWriteSessionId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LinuxWriteSessionId")
            .field("byte_len", &self.0.len())
            .finish()
    }
}

/// Revision-bound request to create or reopen durable local staging for an existing file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinuxWriteOpenRequest {
    key: CloudItemKey,
    base_revision: ContentRevision,
    base_size: u64,
    session_generation: SessionGeneration,
}

impl LinuxWriteOpenRequest {
    /// Creates an existing-file write request from its exact remote snapshot.
    #[must_use]
    pub const fn new(
        key: CloudItemKey,
        base_revision: ContentRevision,
        base_size: u64,
        session_generation: SessionGeneration,
    ) -> Self {
        Self {
            key,
            base_revision,
            base_size,
            session_generation,
        }
    }

    /// Returns the stable item identity.
    #[must_use]
    pub const fn key(&self) -> &CloudItemKey {
        &self.key
    }

    /// Returns the exact remote content revision hydrated into staging.
    #[must_use]
    pub const fn base_revision(&self) -> &ContentRevision {
        &self.base_revision
    }

    /// Returns the exact hydrated byte length.
    #[must_use]
    pub const fn base_size(&self) -> u64 {
        self.base_size
    }

    /// Returns the active mount session generation that owns this open.
    #[must_use]
    pub const fn session_generation(&self) -> SessionGeneration {
        self.session_generation
    }
}

/// Product-owned durable staging session returned after the base bytes are installed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinuxWriteSession {
    id: LinuxWriteSessionId,
    key: CloudItemKey,
    size: u64,
    session_generation: SessionGeneration,
    snapshot: Option<LocalContentSnapshot>,
}

impl LinuxWriteSession {
    /// Creates a staging session response.
    #[must_use]
    pub const fn new(
        id: LinuxWriteSessionId,
        key: CloudItemKey,
        size: u64,
        session_generation: SessionGeneration,
    ) -> Self {
        Self {
            id,
            key,
            size,
            session_generation,
            snapshot: None,
        }
    }

    /// Creates a session reopened from one immutable durable dirty snapshot.
    #[must_use]
    pub fn from_recovered(
        id: LinuxWriteSessionId,
        snapshot: LocalContentSnapshot,
        session_generation: SessionGeneration,
    ) -> Self {
        Self {
            id,
            key: snapshot.item_key().clone(),
            size: snapshot.size(),
            session_generation,
            snapshot: Some(snapshot),
        }
    }

    /// Returns the opaque product-owned session identity.
    #[must_use]
    pub const fn id(&self) -> &LinuxWriteSessionId {
        &self.id
    }

    /// Returns the item whose bytes are staged.
    #[must_use]
    pub const fn key(&self) -> &CloudItemKey {
        &self.key
    }

    /// Returns the current logical staging size.
    #[must_use]
    pub const fn size(&self) -> u64 {
        self.size
    }

    /// Returns the mount session generation bound to this writeback session.
    #[must_use]
    pub const fn session_generation(&self) -> SessionGeneration {
        self.session_generation
    }

    /// Returns the immutable dirty snapshot used to reopen this session, when present.
    #[must_use]
    pub const fn snapshot(&self) -> Option<&LocalContentSnapshot> {
        self.snapshot.as_ref()
    }
}

/// Result of one durably accepted write, truncate, flush, or fsync operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinuxWriteCommit {
    snapshot: LocalContentSnapshot,
}

impl LinuxWriteCommit {
    /// Creates a commit backed by one immutable local generation.
    #[must_use]
    pub const fn new(snapshot: LocalContentSnapshot) -> Self {
        Self { snapshot }
    }

    /// Returns the immutable dirty snapshot that is safe for upload recovery.
    #[must_use]
    pub const fn snapshot(&self) -> &LocalContentSnapshot {
        &self.snapshot
    }

    /// Consumes the commit into its immutable snapshot.
    #[must_use]
    pub fn into_snapshot(self) -> LocalContentSnapshot {
        self.snapshot
    }
}

/// Product-owned durable local-content implementation used by writable FUSE handles.
///
/// A successful mutating method must make both the bytes and returned immutable generation
/// recoverable before it returns. When remote upload is enabled, the product store should also
/// atomically persist a core `ContentUploadIntent` for that exact snapshot before acknowledging the
/// native write. The implementation may compose a filesystem cache, `ContentStorageStore`,
/// `ContentUploadStore`, and `MutationJournalStore`; the Linux adapter does not allocate operation
/// identities, select upload transport, or choose those product persistence details.
#[async_trait]
pub trait LinuxWritebackStore: Send + Sync {
    /// Activates one mount generation and returns durable dirty snapshots for this scope.
    ///
    /// Before this method returns, the implementation must fence lower mount generations from
    /// mutating active writeback state. Products commonly compose this boundary with core's
    /// `MutationJournalStore::activate_session` and their content-storage transaction.
    async fn activate_mount(
        &self,
        scope: &CloudScope,
        session_generation: SessionGeneration,
    ) -> StoreResult<Vec<LocalContentSnapshot>>;

    /// Reopens durable staged bytes for one dirty item without fetching its remote base content.
    ///
    /// `None` means the item has no active dirty snapshot for the requested mount generation.
    /// A returned session must be bound to `session_generation` and carry that snapshot through
    /// [`LinuxWriteSession::snapshot`].
    async fn open_recovered(
        &self,
        key: &CloudItemKey,
        session_generation: SessionGeneration,
    ) -> StoreResult<Option<LinuxWriteSession>>;

    /// Installs or reopens staging from an exact complete remote revision.
    async fn open_existing(
        &self,
        request: &LinuxWriteOpenRequest,
        base_content: Bytes,
    ) -> StoreResult<LinuxWriteSession>;

    /// Reads current staged bytes, including all earlier committed writes on this session.
    async fn read(
        &self,
        session: &LinuxWriteSessionId,
        offset: u64,
        size: u32,
    ) -> StoreResult<Bytes>;

    /// Durably applies one positioned write and returns its immutable dirty generation.
    async fn write(
        &self,
        session: &LinuxWriteSessionId,
        offset: u64,
        bytes: Bytes,
    ) -> StoreResult<LinuxWriteCommit>;

    /// Durably changes the logical file size and returns its immutable dirty generation.
    async fn truncate(
        &self,
        session: &LinuxWriteSessionId,
        size: u64,
    ) -> StoreResult<LinuxWriteCommit>;

    /// Confirms that the latest dirty generation satisfies a flush or fsync durability boundary.
    async fn sync(
        &self,
        session: &LinuxWriteSessionId,
        scope: LinuxSyncScope,
    ) -> StoreResult<Option<LinuxWriteCommit>>;

    /// Releases product-owned mutable session state after all FUSE references are gone.
    async fn close(&self, session: &LinuxWriteSessionId) -> StoreResult<()>;
}

/// What a flush or fsync must make durable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinuxSyncScope {
    /// The data and the metadata: `flush` and `fsync`.
    DataAndMetadata,
    /// The data and only the metadata needed to read it back: `fdatasync`.
    DataOnly,
}

#[derive(Debug, Clone)]
enum OpenFile {
    Writeback {
        inode: LinuxInode,
        access: LinuxFileAccess,
        session: LinuxWriteSessionId,
        size: u64,
        generation: Option<LocalContentGeneration>,
    },
}

type ParentNameKey = (CloudItemId, String);

/// Parent-bucketed name index used by lookup and directory enumeration.
///
/// Keeping the parent as the first hash lookup makes opening one directory proportional to that
/// directory's overlay children rather than to the complete mounted namespace.
#[derive(Debug)]
struct ParentNameIndex<V> {
    by_parent: HashMap<CloudItemId, HashMap<String, V>>,
}

impl<V> Default for ParentNameIndex<V> {
    fn default() -> Self {
        Self {
            by_parent: HashMap::new(),
        }
    }
}

impl<V> ParentNameIndex<V> {
    fn get(&self, key: &ParentNameKey) -> Option<&V> {
        self.by_parent
            .get(&key.0)
            .and_then(|children| children.get(key.1.as_str()))
    }

    fn contains_key(&self, key: &ParentNameKey) -> bool {
        self.get(key).is_some()
    }

    fn insert(&mut self, key: ParentNameKey, value: V) -> Option<V> {
        self.by_parent
            .entry(key.0)
            .or_default()
            .insert(key.1, value)
    }

    fn remove(&mut self, key: &ParentNameKey) -> Option<V> {
        let (removed, empty) = {
            let children = self.by_parent.get_mut(&key.0)?;
            let removed = children.remove(key.1.as_str());
            (removed, children.is_empty())
        };
        if empty {
            self.by_parent.remove(&key.0);
        }
        removed
    }

    fn children(&self, parent: &CloudItemId) -> impl Iterator<Item = (&str, &V)> {
        self.by_parent
            .get(parent)
            .into_iter()
            .flat_map(|children| children.iter().map(|(name, value)| (name.as_str(), value)))
    }
}

#[derive(Default)]
struct WritableState {
    next: u64,
    files: HashMap<LinuxFileHandle, OpenFile>,
    directories: HashMap<LinuxDirectoryHandle, LinuxDirectorySnapshot>,
    dirty_snapshots: HashMap<LinuxInode, LocalContentSnapshot>,
    created_by_inode: HashMap<LinuxInode, LinuxCreatedFile>,
    created_by_key: HashMap<CloudItemKey, LinuxInode>,
    created_by_name: ParentNameIndex<LinuxInode>,
    namespace_by_inode: HashMap<LinuxInode, LinuxNamespaceItem>,
    namespace_by_key: HashMap<CloudItemKey, LinuxInode>,
    namespace_by_name: ParentNameIndex<LinuxInode>,
    remote_by_inode: HashMap<LinuxInode, LinuxRemoteEntry>,
    remote_by_key: HashMap<CloudItemKey, LinuxInode>,
    remote_by_name: ParentNameIndex<LinuxInode>,
    remote_tombstones_by_name: ParentNameIndex<()>,
    remote_deleted_keys: HashSet<CloudItemKey>,
    remote_deleted_inodes: HashSet<LinuxInode>,
    tombstones_by_name: ParentNameIndex<LinuxNamespaceTombstone>,
    deleted_keys: HashSet<CloudItemKey>,
}

impl WritableState {
    fn allocate(&mut self) -> Result<LinuxFileHandle> {
        let current = if self.next == 0 { 1 } else { self.next };
        let Some(next) = current.checked_add(1) else {
            return Err(LinuxCloudFilesError::HandleExhausted);
        };
        self.next = next;
        LinuxFileHandle::new(current)
    }

    fn allocate_directory(&mut self) -> Result<LinuxDirectoryHandle> {
        let current = if self.next == 0 { 1 } else { self.next };
        let Some(next) = current.checked_add(1) else {
            return Err(LinuxCloudFilesError::HandleExhausted);
        };
        self.next = next;
        LinuxDirectoryHandle::new(current)
    }
}

struct WritableEngineInner<B, S> {
    readonly: LinuxReadOnlyEngine<B>,
    store: Arc<S>,
    namespace_store: Option<Arc<dyn LinuxNamespaceMutationStore>>,
    session_generation: SessionGeneration,
    state: Mutex<WritableState>,
}

/// Writable existing-file engine with injected durable local staging.
pub struct LinuxWritableEngine<B, S> {
    inner: Arc<WritableEngineInner<B, S>>,
}

impl<B, S> Clone for LinuxWritableEngine<B, S> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<B, S> LinuxWritableEngine<B, S>
where
    B: CloudFilesBackend + 'static,
    S: LinuxWritebackStore + 'static,
{
    /// Activates one mount generation and restores durable dirty snapshots before exposure.
    /// # Errors
    ///
    /// Returns an error when validation fails or an underlying backend, store, or platform
    /// operation fails.
    pub async fn activate(
        readonly: LinuxReadOnlyEngine<B>,
        store: Arc<S>,
        session_generation: SessionGeneration,
    ) -> Result<Self> {
        Self::activate_inner(readonly, store, None, Vec::new(), session_generation).await
    }

    /// Activates writeback plus a durable namespace port for native regular-file creation.
    /// # Errors
    ///
    /// Returns an error when validation fails or an underlying backend, store, or platform
    /// operation fails.
    pub async fn activate_with_namespace<N>(
        readonly: LinuxReadOnlyEngine<B>,
        store: Arc<S>,
        namespace_store: Arc<N>,
        session_generation: SessionGeneration,
    ) -> Result<Self>
    where
        N: LinuxNamespaceMutationStore + 'static,
    {
        Self::activate_inner(
            readonly,
            store,
            Some(namespace_store),
            Vec::new(),
            session_generation,
        )
        .await
    }

    /// Activates namespace/writeback state with product-persisted remote inode mappings.
    /// # Errors
    ///
    /// Returns an error when validation fails or an underlying backend, store, or platform
    /// operation fails.
    pub async fn activate_with_namespace_and_remote<N>(
        readonly: LinuxReadOnlyEngine<B>,
        store: Arc<S>,
        namespace_store: Arc<N>,
        remote_entries: Vec<LinuxRemoteEntry>,
        session_generation: SessionGeneration,
    ) -> Result<Self>
    where
        N: LinuxNamespaceMutationStore + 'static,
    {
        Self::activate_inner(
            readonly,
            store,
            Some(namespace_store),
            remote_entries,
            session_generation,
        )
        .await
    }

    async fn activate_inner(
        readonly: LinuxReadOnlyEngine<B>,
        store: Arc<S>,
        namespace_store: Option<Arc<dyn LinuxNamespaceMutationStore>>,
        remote_entries: Vec<LinuxRemoteEntry>,
        session_generation: SessionGeneration,
    ) -> Result<Self> {
        let created = match namespace_store.as_ref() {
            Some(namespace_store) => {
                namespace_store
                    .activate_namespace(readonly.inode_table().scope(), session_generation)
                    .await?
            }
            None => Vec::new(),
        };
        let snapshots = store
            .activate_mount(readonly.inode_table().scope(), session_generation)
            .await?;
        let overlay = match namespace_store.as_ref() {
            Some(namespace_store) => {
                namespace_store
                    .activate_namespace_overlay(readonly.inode_table().scope(), session_generation)
                    .await?
            }
            None => LinuxNamespaceOverlay::default(),
        };
        let engine = Self {
            inner: Arc::new(WritableEngineInner {
                readonly,
                store,
                namespace_store,
                session_generation,
                state: Mutex::new(WritableState::default()),
            }),
        };
        engine.restore_namespace_overlay(overlay)?;
        engine.restore_remote_overlay(remote_entries).await?;
        engine.restore_created_files(created).await?;
        engine.restore_dirty_snapshots(snapshots)?;
        Ok(engine)
    }

    /// Returns the underlying read-only engine used for metadata and directory operations.
    #[must_use]
    pub fn readonly(&self) -> &LinuxReadOnlyEngine<B> {
        &self.inner.readonly
    }

    /// Returns the durable mount generation that owns this engine's writeback sessions.
    #[must_use]
    pub fn session_generation(&self) -> SessionGeneration {
        self.inner.session_generation
    }
}
