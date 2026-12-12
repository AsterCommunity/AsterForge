//! Linux writeback contract coverage across locks, content reads, and item state.
#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    clippy::map_err_ignore,
    reason = "test code: a panic fails the test"
)]

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use aster_forge_cloud_files_core::{
    BackendResult, ChangeCursor, ChangePage, CloudBackendError, CloudBackendErrorKind,
    CloudContentBackend, CloudContentMetadata, CloudFilesBackend, CloudFilesCapabilities,
    CloudFilesCoreError, CloudItem, CloudItemId, CloudItemKey, CloudItemPage, CloudMetadataBackend,
    CloudNamespaceId, CloudRootId, CloudScope, ContentReadRange, ContentReadRequest,
    ContentReadResponse, ContentRevision, LocalContentGeneration, LocalContentReference,
    LocalContentSnapshot, MetadataRevision, PageCursor, SessionGeneration, StoreResult,
};
use aster_forge_cloud_files_linux::{
    LINUX_ROOT_INODE, LinuxAttributePolicy, LinuxCloudFilesError, LinuxFileAccess, LinuxInode,
    LinuxInodeGeneration, LinuxInodeRecord, LinuxInodeTable, LinuxReadOnlyEngine, LinuxSyncScope,
    LinuxWritableEngine, LinuxWriteCommit, LinuxWriteOpenRequest, LinuxWriteSession,
    LinuxWriteSessionId, LinuxWritebackStore,
};
use async_trait::async_trait;
use bytes::Bytes;

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[derive(Clone)]
struct FixtureBackend {
    scope: CloudScope,
    root: CloudItem,
    file: CloudItem,
    bytes: Bytes,
    content_reads: Arc<AtomicUsize>,
    wrong_content_revision: bool,
}

impl FixtureBackend {
    fn new() -> Self {
        let scope = CloudScope::new(
            CloudNamespaceId::new("linux-write-test").expect("namespace should be valid"),
            CloudRootId::new("root").expect("root id should be valid"),
        );
        let root_key = CloudItemKey::new(
            scope.clone(),
            CloudItemId::new("root").expect("item id should be valid"),
        );
        let file_key = CloudItemKey::new(
            scope.clone(),
            CloudItemId::new("file").expect("item id should be valid"),
        );
        let bytes = Bytes::from_static(b"abcdef");
        let root = CloudItem::directory(
            root_key.clone(),
            None,
            "root",
            MetadataRevision::from_slice(b"root-m1").expect("revision should be valid"),
        )
        .expect("root should be valid");
        let file = CloudItem::file(
            file_key,
            root_key.item_id().clone(),
            "file.txt",
            MetadataRevision::from_slice(b"file-m1").expect("revision should be valid"),
            CloudContentMetadata::new(
                ContentRevision::from_slice(b"file-c1").expect("revision should be valid"),
                None,
                u64::try_from(bytes.len()).expect("fixture length should fit u64"),
            ),
        )
        .expect("file should be valid");
        Self {
            scope,
            root,
            file,
            bytes,
            content_reads: Arc::new(AtomicUsize::new(0)),
            wrong_content_revision: false,
        }
    }

    /// Answers content reads with bytes of another content revision.
    fn with_wrong_content_revision(self) -> Self {
        Self {
            wrong_content_revision: true,
            ..self
        }
    }

    fn content_reads(&self) -> usize {
        self.content_reads.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl CloudMetadataBackend for FixtureBackend {
    async fn get_item(&self, key: &CloudItemKey) -> BackendResult<CloudItem> {
        if key == self.root.key() {
            Ok(self.root.clone())
        } else if key == self.file.key() {
            Ok(self.file.clone())
        } else {
            Err(CloudBackendError::new(CloudBackendErrorKind::NotFound))
        }
    }

    async fn list_children(
        &self,
        parent: &CloudItemKey,
        cursor: Option<&PageCursor>,
    ) -> BackendResult<CloudItemPage> {
        if cursor.is_some() {
            return Err(CloudBackendError::new(
                CloudBackendErrorKind::InvalidRequest,
            ));
        }
        if parent == self.root.key() {
            Ok(CloudItemPage::new(vec![self.file.clone()], None))
        } else {
            Err(CloudBackendError::new(CloudBackendErrorKind::NotFound))
        }
    }

    async fn changes_since(
        &self,
        scope: &CloudScope,
        _cursor: Option<&ChangeCursor>,
    ) -> BackendResult<ChangePage> {
        if scope != &self.scope {
            return Err(CloudBackendError::new(CloudBackendErrorKind::NotFound));
        }
        Err(CloudBackendError::new(CloudBackendErrorKind::Unsupported))
    }
}

#[async_trait]
impl CloudContentBackend for FixtureBackend {
    async fn read_content(
        &self,
        request: &ContentReadRequest,
    ) -> BackendResult<ContentReadResponse> {
        self.content_reads.fetch_add(1, Ordering::SeqCst);
        let content = self
            .file
            .content()
            .expect("fixture file should have content");
        if request.key() != self.file.key() || request.revision() != content.revision() {
            return Err(CloudBackendError::new(
                CloudBackendErrorKind::PreconditionFailed,
            ));
        }
        let total = u64::try_from(self.bytes.len())
            .map_err(|_| CloudBackendError::new(CloudBackendErrorKind::InvalidResponse))?;
        let (offset, bytes) = match request.read_range() {
            ContentReadRange::Whole => (0, self.bytes.clone()),
            ContentReadRange::Range(range) => {
                let start = usize::try_from(range.offset())
                    .map_err(|_| CloudBackendError::new(CloudBackendErrorKind::InvalidRequest))?;
                let end = usize::try_from(range.end_exclusive().min(total))
                    .map_err(|_| CloudBackendError::new(CloudBackendErrorKind::InvalidRequest))?;
                (
                    range.offset(),
                    self.bytes.slice(start.min(self.bytes.len())..end),
                )
            }
        };
        let revision = if self.wrong_content_revision {
            ContentRevision::from_slice(b"file-c2").expect("revision should be valid")
        } else {
            content.revision().clone()
        };
        ContentReadResponse::new(revision, offset, bytes, total)
            .map_err(|_| CloudBackendError::new(CloudBackendErrorKind::InvalidResponse))
    }
}

impl CloudFilesBackend for FixtureBackend {
    fn capabilities(&self) -> CloudFilesCapabilities {
        CloudFilesCapabilities::default()
    }
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "the fields are independent failure-injection switches for the writeback contract"
)]
#[derive(Default)]
struct MemoryWritebackState {
    active_generation: Option<SessionGeneration>,
    next_session: u64,
    next_generation: u64,
    sessions: HashMap<LinuxWriteSessionId, (CloudItemKey, Vec<u8>, Option<LocalContentSnapshot>)>,
    session_generations: HashMap<LinuxWriteSessionId, SessionGeneration>,
    durable: HashMap<CloudItemKey, (Vec<u8>, LocalContentSnapshot)>,
    closed: Vec<LinuxWriteSessionId>,
    partial_reads: bool,
    wrong_open_key: bool,
    wrong_commit_key: bool,
    wrong_recovered_session_generation: bool,
    recovery_override: Option<Vec<LocalContentSnapshot>>,
    conflicting_sync_snapshot: bool,
    regress_generation: bool,
    defer_first_commit: bool,
}

#[derive(Default)]
struct MemoryWritebackStore {
    state: Mutex<MemoryWritebackState>,
    first_commit_ready: tokio::sync::Notify,
    release_first_commit: tokio::sync::Notify,
}

impl MemoryWritebackStore {
    fn configure(&self, update: impl FnOnce(&mut MemoryWritebackState)) {
        update(&mut lock(&self.state));
    }

    fn commit(
        state: &mut MemoryWritebackState,
        session: &LinuxWriteSessionId,
    ) -> StoreResult<LinuxWriteCommit> {
        let regress = state.regress_generation;
        let wrong_key = state.wrong_commit_key;
        if !regress {
            state.next_generation += 1;
        }
        let generation = if regress { 1 } else { state.next_generation };
        let (key, bytes, snapshot) = {
            let (key, bytes, latest) = state.sessions.get_mut(session).ok_or_else(|| {
                aster_forge_cloud_files_core::CloudFilesStoreError::new(
                    aster_forge_cloud_files_core::CloudFilesStoreErrorKind::NotFound,
                    "missing write session",
                )
            })?;
            let snapshot_key = if wrong_key {
                CloudItemKey::new(
                    key.scope().clone(),
                    CloudItemId::new("wrong-item").expect("fixture id should be valid"),
                )
            } else {
                key.clone()
            };
            let snapshot = LocalContentSnapshot::new(
                snapshot_key,
                LocalContentGeneration::new(generation).expect("generation should be non-zero"),
                LocalContentReference::new(format!("memory-write-{generation}"))
                    .expect("reference should be valid"),
                u64::try_from(bytes.len()).expect("fixture length should fit u64"),
                None,
            );
            *latest = Some(snapshot.clone());
            (key.clone(), bytes.clone(), snapshot)
        };
        state.durable.insert(key, (bytes, snapshot.clone()));
        Ok(LinuxWriteCommit::new(snapshot))
    }

    fn active_generation(
        state: &MemoryWritebackState,
        session: &LinuxWriteSessionId,
    ) -> StoreResult<()> {
        let generation = state.session_generations.get(session).ok_or_else(|| {
            aster_forge_cloud_files_core::CloudFilesStoreError::new(
                aster_forge_cloud_files_core::CloudFilesStoreErrorKind::NotFound,
                "missing write session generation",
            )
        })?;
        if state.active_generation != Some(*generation) {
            return Err(aster_forge_cloud_files_core::CloudFilesStoreError::new(
                aster_forge_cloud_files_core::CloudFilesStoreErrorKind::Conflict,
                "write session was fenced by a newer mount generation",
            ));
        }
        Ok(())
    }
}

#[async_trait]
impl LinuxWritebackStore for MemoryWritebackStore {
    async fn activate_mount(
        &self,
        scope: &CloudScope,
        session_generation: SessionGeneration,
    ) -> StoreResult<Vec<LocalContentSnapshot>> {
        let mut state = lock(&self.state);
        if state
            .active_generation
            .is_some_and(|current| session_generation < current)
        {
            return Err(aster_forge_cloud_files_core::CloudFilesStoreError::new(
                aster_forge_cloud_files_core::CloudFilesStoreErrorKind::Conflict,
                "mount generation regressed",
            ));
        }
        state.active_generation = Some(session_generation);
        if let Some(snapshots) = state.recovery_override.clone() {
            return Ok(snapshots);
        }
        Ok(state
            .durable
            .iter()
            .filter(|(key, _)| key.scope() == scope)
            .map(|(_, (_, snapshot))| snapshot.clone())
            .collect())
    }

    async fn open_recovered(
        &self,
        key: &CloudItemKey,
        session_generation: SessionGeneration,
    ) -> StoreResult<Option<LinuxWriteSession>> {
        let mut state = lock(&self.state);
        if state.active_generation != Some(session_generation) {
            return Err(aster_forge_cloud_files_core::CloudFilesStoreError::new(
                aster_forge_cloud_files_core::CloudFilesStoreErrorKind::Conflict,
                "recovered open used a fenced mount generation",
            ));
        }
        let Some((bytes, snapshot)) = state.durable.get(key).cloned() else {
            return Ok(None);
        };
        state.next_session += 1;
        let id = LinuxWriteSessionId::new(format!("session-{}", state.next_session))
            .expect("session should be valid");
        state
            .sessions
            .insert(id.clone(), (key.clone(), bytes, Some(snapshot.clone())));
        state
            .session_generations
            .insert(id.clone(), session_generation);
        let returned_generation = if state.wrong_recovered_session_generation {
            SessionGeneration::new(session_generation.get() + 1)
                .expect("fixture generation should be valid")
        } else {
            session_generation
        };
        Ok(Some(LinuxWriteSession::from_recovered(
            id,
            snapshot,
            returned_generation,
        )))
    }

    async fn open_existing(
        &self,
        request: &LinuxWriteOpenRequest,
        base_content: Bytes,
    ) -> StoreResult<LinuxWriteSession> {
        let mut state = lock(&self.state);
        if state.active_generation != Some(request.session_generation()) {
            return Err(aster_forge_cloud_files_core::CloudFilesStoreError::new(
                aster_forge_cloud_files_core::CloudFilesStoreErrorKind::Conflict,
                "fresh open used a fenced mount generation",
            ));
        }
        state.next_session += 1;
        let id = LinuxWriteSessionId::new(format!("session-{}", state.next_session))
            .expect("session should be valid");
        let key = if state.wrong_open_key {
            CloudItemKey::new(
                request.key().scope().clone(),
                CloudItemId::new("wrong-open").expect("fixture id should be valid"),
            )
        } else {
            request.key().clone()
        };
        state.sessions.insert(
            id.clone(),
            (request.key().clone(), base_content.to_vec(), None),
        );
        state
            .session_generations
            .insert(id.clone(), request.session_generation());
        Ok(LinuxWriteSession::new(
            id,
            key,
            request.base_size(),
            request.session_generation(),
        ))
    }

    async fn read(
        &self,
        session: &LinuxWriteSessionId,
        offset: u64,
        size: u32,
    ) -> StoreResult<Bytes> {
        let state = lock(&self.state);
        let (_, bytes, _) = state.sessions.get(session).ok_or_else(|| {
            aster_forge_cloud_files_core::CloudFilesStoreError::new(
                aster_forge_cloud_files_core::CloudFilesStoreErrorKind::NotFound,
                "missing write session",
            )
        })?;
        let start = usize::try_from(offset)
            .unwrap_or(bytes.len())
            .min(bytes.len());
        let mut end = start.saturating_add(size as usize).min(bytes.len());
        if state.partial_reads && end > start {
            end -= 1;
        }
        Ok(Bytes::copy_from_slice(&bytes[start..end]))
    }

    async fn write(
        &self,
        session: &LinuxWriteSessionId,
        offset: u64,
        bytes: Bytes,
    ) -> StoreResult<LinuxWriteCommit> {
        let (commit, defer) = {
            let mut state = lock(&self.state);
            Self::active_generation(&state, session)?;
            let (_, target, _) = state.sessions.get_mut(session).ok_or_else(|| {
                aster_forge_cloud_files_core::CloudFilesStoreError::new(
                    aster_forge_cloud_files_core::CloudFilesStoreErrorKind::NotFound,
                    "missing write session",
                )
            })?;
            let start = usize::try_from(offset).map_err(|_| {
                aster_forge_cloud_files_core::CloudFilesStoreError::new(
                    aster_forge_cloud_files_core::CloudFilesStoreErrorKind::InvalidTransition,
                    "offset does not fit memory fixture",
                )
            })?;
            let end = start.checked_add(bytes.len()).ok_or_else(|| {
                aster_forge_cloud_files_core::CloudFilesStoreError::new(
                    aster_forge_cloud_files_core::CloudFilesStoreErrorKind::InvalidTransition,
                    "write end overflow",
                )
            })?;
            if target.len() < end {
                target.resize(end, 0);
            }
            target[start..end].copy_from_slice(&bytes);
            let commit = Self::commit(&mut state, session)?;
            let defer = state.defer_first_commit && commit.snapshot().generation().get() == 1;
            (commit, defer)
        };
        if defer {
            self.first_commit_ready.notify_one();
            self.release_first_commit.notified().await;
        }
        Ok(commit)
    }

    async fn truncate(
        &self,
        session: &LinuxWriteSessionId,
        size: u64,
    ) -> StoreResult<LinuxWriteCommit> {
        let mut state = lock(&self.state);
        Self::active_generation(&state, session)?;
        let (_, target, _) = state.sessions.get_mut(session).ok_or_else(|| {
            aster_forge_cloud_files_core::CloudFilesStoreError::new(
                aster_forge_cloud_files_core::CloudFilesStoreErrorKind::NotFound,
                "missing write session",
            )
        })?;
        let size = usize::try_from(size).map_err(|_| {
            aster_forge_cloud_files_core::CloudFilesStoreError::new(
                aster_forge_cloud_files_core::CloudFilesStoreErrorKind::InvalidTransition,
                "size does not fit memory fixture",
            )
        })?;
        target.resize(size, 0);
        Self::commit(&mut state, session)
    }

    async fn sync(
        &self,
        session: &LinuxWriteSessionId,
        _scope: LinuxSyncScope,
    ) -> StoreResult<Option<LinuxWriteCommit>> {
        let state = lock(&self.state);
        Self::active_generation(&state, session)?;
        let latest = state
            .sessions
            .get(session)
            .ok_or_else(|| {
                aster_forge_cloud_files_core::CloudFilesStoreError::new(
                    aster_forge_cloud_files_core::CloudFilesStoreErrorKind::NotFound,
                    "missing write session",
                )
            })?
            .2
            .clone();
        let latest = if state.conflicting_sync_snapshot {
            latest.map(|snapshot| {
                LocalContentSnapshot::new(
                    snapshot.item_key().clone(),
                    snapshot.generation(),
                    LocalContentReference::new("conflicting-sync-reference")
                        .expect("reference should be valid"),
                    snapshot.size(),
                    None,
                )
            })
        } else {
            latest
        };
        Ok(latest.map(LinuxWriteCommit::new))
    }

    async fn close(&self, session: &LinuxWriteSessionId) -> StoreResult<()> {
        let mut state = lock(&self.state);
        state.sessions.remove(session).ok_or_else(|| {
            aster_forge_cloud_files_core::CloudFilesStoreError::new(
                aster_forge_cloud_files_core::CloudFilesStoreErrorKind::NotFound,
                "missing write session",
            )
        })?;
        state.session_generations.remove(session);
        state.closed.push(session.clone());
        Ok(())
    }
}

fn fixture_readonly(backend: FixtureBackend) -> (LinuxReadOnlyEngine<FixtureBackend>, LinuxInode) {
    let root = LinuxInodeRecord::new(
        backend.root.key().clone(),
        LINUX_ROOT_INODE,
        LinuxInodeGeneration::new(1).expect("generation should be valid"),
    );
    let file_inode = LinuxInode::new(2).expect("inode should be valid");
    let file = LinuxInodeRecord::new(
        backend.file.key().clone(),
        file_inode,
        LinuxInodeGeneration::new(1).expect("generation should be valid"),
    );
    (
        LinuxReadOnlyEngine::new(
            std::sync::Arc::new(backend),
            std::sync::Arc::new(
                LinuxInodeTable::new(root, [file]).expect("inode table should be valid"),
            ),
            LinuxAttributePolicy::new(1000, 1000, 0o644, 0o755, Duration::ZERO)
                .expect("attribute policy should be valid"),
            aster_forge_cloud_files_core::ReadAhead::new(
                aster_forge_cloud_files_core::ReadAheadPolicy::DEFAULT,
                0,
                aster_forge_cloud_files_linux::spawn_read_ahead,
            ),
        ),
        file_inode,
    )
}

async fn fixture_engine() -> (
    LinuxWritableEngine<FixtureBackend, MemoryWritebackStore>,
    std::sync::Arc<MemoryWritebackStore>,
    LinuxInode,
) {
    fixture_engine_with(FixtureBackend::new()).await
}

async fn fixture_engine_with(
    backend: FixtureBackend,
) -> (
    LinuxWritableEngine<FixtureBackend, MemoryWritebackStore>,
    std::sync::Arc<MemoryWritebackStore>,
    LinuxInode,
) {
    let (readonly, file_inode) = fixture_readonly(backend);
    let store = std::sync::Arc::new(MemoryWritebackStore::default());
    (
        LinuxWritableEngine::activate(
            readonly,
            store.clone(),
            SessionGeneration::new(1).expect("session generation should be valid"),
        )
        .await
        .expect("mount activation should succeed"),
        store,
        file_inode,
    )
}

fn local_snapshot(key: CloudItemKey, generation: u64, size: u64) -> LocalContentSnapshot {
    LocalContentSnapshot::new(
        key,
        LocalContentGeneration::new(generation).expect("generation should be valid"),
        LocalContentReference::new(format!("recovery-{generation}"))
            .expect("reference should be valid"),
        size,
        None,
    )
}

#[path = "writeback_contract/generations.rs"]
mod generations;
#[path = "writeback_contract/io.rs"]
mod io;
