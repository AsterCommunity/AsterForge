//! Upload runner generation, cache key, and intent snapshot boundary contracts.
#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    clippy::map_err_ignore,
    reason = "test code: a panic fails the test"
)]

mod support;

use std::{collections::VecDeque, sync::Mutex};

use aster_forge_cloud_files_core::{
    BackendResult, CloudBackendError, CloudBackendErrorKind, CloudContentMetadata,
    CloudContentUploadBackend, CloudFilesCoreError, CloudFilesStoreError, CloudFilesStoreErrorKind,
    CloudItem, ContentCacheKey, ContentLeaseId, ContentRevision, ContentStorageEntry,
    ContentStorageMode, ContentStorageStore, ContentUploadChunk, ContentUploadChunkAck,
    ContentUploadIntent, ContentUploadRunError, ContentUploadRunOutcome, ContentUploadRunner,
    ContentUploadSession, ContentUploadSessionId, ContentUploadState, ContentUploadStore,
    LocalContentGeneration, LocalContentReference, LocalContentSnapshot,
    LocalContentSnapshotReader, MetadataRevision, MutationRemoteOutcome, OperationId,
    RemoteIdempotencyKey, SessionGeneration, StoreResult,
};
use async_trait::async_trait;
use bytes::Bytes;

use support::{
    SyntheticBackend, content_storage::MemoryContentStorageStore, failure_injection::FailurePoint,
};

fn generation(value: u64) -> SessionGeneration {
    SessionGeneration::new(value).expect("session generation fixture should be valid")
}

fn local_generation(value: u64) -> LocalContentGeneration {
    LocalContentGeneration::new(value).expect("local generation fixture should be valid")
}

fn cache_key(backend: &SyntheticBackend) -> ContentCacheKey {
    ContentCacheKey::new(
        backend.moved_file().key().clone(),
        ContentRevision::from_slice(b"upload-runner-base")
            .expect("content revision fixture should be valid"),
    )
}

fn snapshot(backend: &SyntheticBackend, bytes: &Bytes) -> LocalContentSnapshot {
    LocalContentSnapshot::new(
        backend.moved_file().key().clone(),
        local_generation(1),
        LocalContentReference::new("upload-runner-source")
            .expect("local reference fixture should be valid"),
        u64::try_from(bytes.len()).expect("fixture length should fit u64"),
        None,
    )
}

fn intent(backend: &SyntheticBackend, bytes: &Bytes) -> ContentUploadIntent {
    ContentUploadIntent::new(
        OperationId::new("upload-runner-operation").expect("operation fixture should be valid"),
        RemoteIdempotencyKey::new("upload-runner-idempotency")
            .expect("idempotency fixture should be valid"),
        cache_key(backend),
        snapshot(backend, bytes),
        ContentLeaseId::new("upload-runner-lease").expect("lease fixture should be valid"),
        generation(1),
    )
    .expect("upload intent fixture should be valid")
}

async fn prepare_store(store: &MemoryContentStorageStore, intent: &ContentUploadIntent) {
    store.activate_content_upload_generation(
        intent.base_cache_key().item_key().scope().clone(),
        generation(1),
    );
    store
        .create_content_entry(ContentStorageEntry::new(
            intent.base_cache_key().clone(),
            ContentStorageMode::ProviderManaged,
            intent.snapshot().size(),
        ))
        .await
        .expect("content entry should be created");
    store
        .mark_content_dirty(intent.base_cache_key(), intent.snapshot().clone())
        .await
        .expect("dirty snapshot should be recorded");
}

fn upload_session(accepted_offset: u64) -> ContentUploadSession {
    ContentUploadSession::new(
        ContentUploadSessionId::new("scripted-session")
            .expect("upload session fixture should be valid"),
        accepted_offset,
    )
}

async fn persist_upload(store: &MemoryContentStorageStore, intent: &ContentUploadIntent) {
    prepare_store(store, intent).await;
    store
        .persist_content_upload_intent(intent.clone(), generation(1))
        .await
        .expect("upload intent should persist");
}

fn uploaded_item(intent: &ContentUploadIntent, revision: &str) -> CloudItem {
    let fixture = SyntheticBackend::full();
    let current = fixture.moved_file();
    CloudItem::file(
        intent.snapshot().item_key().clone(),
        current
            .parent_id()
            .expect("synthetic file should have a parent")
            .clone(),
        current.name(),
        MetadataRevision::from_slice(format!("metadata-{revision}").as_bytes())
            .expect("metadata revision fixture should be valid"),
        CloudContentMetadata::new(
            ContentRevision::from_slice(revision.as_bytes())
                .expect("content revision fixture should be valid"),
            None,
            intent.snapshot().size(),
        ),
    )
    .expect("uploaded item fixture should be valid")
}

#[derive(Debug, Default)]
struct ReaderControls {
    partial_once: bool,
    fail_once: bool,
}

#[derive(Debug)]
struct MemorySnapshotReader {
    bytes: Bytes,
    reads: Mutex<Vec<(u64, u64)>>,
    controls: Mutex<ReaderControls>,
}

impl MemorySnapshotReader {
    fn new(bytes: Bytes) -> Self {
        Self {
            bytes,
            reads: Mutex::new(Vec::new()),
            controls: Mutex::new(ReaderControls::default()),
        }
    }

    fn partial_once(&self) {
        self.controls
            .lock()
            .expect("reader controls mutex should not be poisoned")
            .partial_once = true;
    }

    fn fail_once(&self) {
        self.controls
            .lock()
            .expect("reader controls mutex should not be poisoned")
            .fail_once = true;
    }

    fn reads(&self) -> Vec<(u64, u64)> {
        self.reads
            .lock()
            .expect("reader calls mutex should not be poisoned")
            .clone()
    }
}

#[async_trait]
impl LocalContentSnapshotReader for MemorySnapshotReader {
    async fn read_snapshot(
        &self,
        _snapshot: &LocalContentSnapshot,
        offset: u64,
        length: u64,
    ) -> StoreResult<Bytes> {
        self.reads
            .lock()
            .expect("reader calls mutex should not be poisoned")
            .push((offset, length));
        let mut controls = self
            .controls
            .lock()
            .expect("reader controls mutex should not be poisoned");
        if std::mem::take(&mut controls.fail_once) {
            return Err(CloudFilesStoreError::new(
                CloudFilesStoreErrorKind::PersistenceFailure,
                "injected immutable source failure",
            ));
        }
        let length = if std::mem::take(&mut controls.partial_once) {
            length.saturating_sub(1)
        } else {
            length
        };
        drop(controls);
        let start = usize::try_from(offset).map_err(|_| {
            CloudFilesStoreError::new(
                CloudFilesStoreErrorKind::PersistenceFailure,
                "source offset exceeded usize",
            )
        })?;
        let end = usize::try_from(offset + length).map_err(|_| {
            CloudFilesStoreError::new(
                CloudFilesStoreErrorKind::PersistenceFailure,
                "source end exceeded usize",
            )
        })?;
        Ok(self.bytes.slice(start..end))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CommitPlan {
    Committed,
    Unknown,
    PreconditionFailed,
    Fail,
}

#[derive(Debug)]
struct UploadBackendState {
    remote: Vec<u8>,
    start_calls: usize,
    chunks: Vec<(u64, Bytes)>,
    commit_calls: usize,
    reconcile_calls: usize,
    start_offset_override: Option<u64>,
    bad_ack_once: bool,
    chunk_fail_once: bool,
    chunk_conflict_once: bool,
    chunk_reconcile_calls: usize,
    commit_plans: VecDeque<CommitPlan>,
    reconcile_plans: VecDeque<CommitPlan>,
}

impl Default for UploadBackendState {
    fn default() -> Self {
        Self {
            remote: Vec::new(),
            start_calls: 0,
            chunks: Vec::new(),
            commit_calls: 0,
            reconcile_calls: 0,
            start_offset_override: None,
            bad_ack_once: false,
            chunk_fail_once: false,
            chunk_conflict_once: false,
            chunk_reconcile_calls: 0,
            commit_plans: VecDeque::from([CommitPlan::Committed]),
            reconcile_plans: VecDeque::from([CommitPlan::Committed]),
        }
    }
}

#[derive(Debug, Default)]
struct ScriptedUploadBackend {
    state: Mutex<UploadBackendState>,
}

impl ScriptedUploadBackend {
    fn with_remote(bytes: &[u8]) -> Self {
        let state = UploadBackendState {
            remote: bytes.to_vec(),
            ..UploadBackendState::default()
        };
        Self {
            state: Mutex::new(state),
        }
    }

    fn set_start_offset(&self, offset: u64) {
        self.state
            .lock()
            .expect("upload backend mutex should not be poisoned")
            .start_offset_override = Some(offset);
    }

    fn bad_ack_once(&self) {
        self.state
            .lock()
            .expect("upload backend mutex should not be poisoned")
            .bad_ack_once = true;
    }

    fn fail_chunk_once(&self) {
        self.state
            .lock()
            .expect("upload backend mutex should not be poisoned")
            .chunk_fail_once = true;
    }

    fn conflict_chunk_once(&self) {
        self.state
            .lock()
            .expect("upload backend mutex should not be poisoned")
            .chunk_conflict_once = true;
    }

    fn set_commit_plans(&self, plans: impl IntoIterator<Item = CommitPlan>) {
        self.state
            .lock()
            .expect("upload backend mutex should not be poisoned")
            .commit_plans = plans.into_iter().collect();
    }

    fn set_reconcile_plans(&self, plans: impl IntoIterator<Item = CommitPlan>) {
        self.state
            .lock()
            .expect("upload backend mutex should not be poisoned")
            .reconcile_plans = plans.into_iter().collect();
    }
}

fn plan_outcome(
    plan: CommitPlan,
    intent: &ContentUploadIntent,
) -> BackendResult<MutationRemoteOutcome> {
    match plan {
        CommitPlan::Committed => Ok(MutationRemoteOutcome::Committed {
            item: Some(uploaded_item(intent, "uploaded-content")),
        }),
        CommitPlan::Unknown => Ok(MutationRemoteOutcome::RemoteOutcomeUnknown),
        CommitPlan::PreconditionFailed => Ok(MutationRemoteOutcome::PreconditionFailed {
            metadata_revision: None,
            content_revision: Some(
                ContentRevision::from_slice(b"remote-newer")
                    .expect("revision fixture should be valid"),
            ),
        }),
        CommitPlan::Fail => Err(CloudBackendError::retryable(
            CloudBackendErrorKind::TemporarilyUnavailable,
        )),
    }
}

#[async_trait]
impl CloudContentUploadBackend for ScriptedUploadBackend {
    async fn start_upload(
        &self,
        _intent: &ContentUploadIntent,
    ) -> BackendResult<ContentUploadSession> {
        let mut state = self
            .state
            .lock()
            .expect("upload backend mutex should not be poisoned");
        state.start_calls += 1;
        let accepted_offset = state.start_offset_override.unwrap_or(
            u64::try_from(state.remote.len())
                .map_err(|_| CloudBackendError::new(CloudBackendErrorKind::InvalidResponse))?,
        );
        Ok(ContentUploadSession::new(
            ContentUploadSessionId::new("scripted-session")
                .map_err(|_| CloudBackendError::new(CloudBackendErrorKind::Internal))?,
            accepted_offset,
        ))
    }

    async fn upload_chunk(
        &self,
        intent: &ContentUploadIntent,
        chunk: &ContentUploadChunk,
    ) -> BackendResult<ContentUploadChunkAck> {
        let mut state = self
            .state
            .lock()
            .expect("upload backend mutex should not be poisoned");
        if std::mem::take(&mut state.chunk_fail_once) {
            return Err(CloudBackendError::retryable(
                CloudBackendErrorKind::TemporarilyUnavailable,
            ));
        }
        let durable_session = ContentUploadSession::new(chunk.session_id().clone(), chunk.offset());
        chunk
            .validate_for(intent, &durable_session)
            .map_err(|_| CloudBackendError::new(CloudBackendErrorKind::InvalidRequest))?;
        let start = usize::try_from(chunk.offset())
            .map_err(|_| CloudBackendError::new(CloudBackendErrorKind::InvalidRequest))?;
        let end = usize::try_from(chunk.end_exclusive())
            .map_err(|_| CloudBackendError::new(CloudBackendErrorKind::InvalidRequest))?;
        if start == state.remote.len() {
            state.remote.extend_from_slice(chunk.bytes());
        } else if end <= state.remote.len() && state.remote[start..end] == chunk.bytes()[..] {
            // Concurrent/restarted replay of the exact immutable range is idempotent.
        } else {
            return Err(CloudBackendError::new(
                CloudBackendErrorKind::PreconditionFailed,
            ));
        }
        state.chunks.push((chunk.offset(), chunk.bytes().clone()));
        if std::mem::take(&mut state.chunk_conflict_once) {
            return Err(CloudBackendError::new(CloudBackendErrorKind::Conflict));
        }
        let accepted_offset = if std::mem::take(&mut state.bad_ack_once) {
            chunk.offset()
        } else {
            chunk.end_exclusive()
        };
        Ok(ContentUploadChunkAck::new(
            chunk.session_id().clone(),
            accepted_offset,
        ))
    }

    async fn reconcile_upload_chunk(
        &self,
        _intent: &ContentUploadIntent,
        session: &ContentUploadSession,
        chunk: &ContentUploadChunk,
    ) -> BackendResult<ContentUploadChunkAck> {
        let mut state = self
            .state
            .lock()
            .expect("upload backend mutex should not be poisoned");
        state.chunk_reconcile_calls += 1;
        let start = usize::try_from(chunk.offset())
            .map_err(|_| CloudBackendError::new(CloudBackendErrorKind::InvalidRequest))?;
        let end = usize::try_from(chunk.end_exclusive())
            .map_err(|_| CloudBackendError::new(CloudBackendErrorKind::InvalidRequest))?;
        if end > state.remote.len() || state.remote.get(start..end) != Some(chunk.bytes()) {
            return Err(CloudBackendError::new(CloudBackendErrorKind::Conflict));
        }
        Ok(ContentUploadChunkAck::new(
            session.id().clone(),
            chunk.end_exclusive(),
        ))
    }

    async fn commit_upload(
        &self,
        intent: &ContentUploadIntent,
        session: &ContentUploadSession,
    ) -> BackendResult<MutationRemoteOutcome> {
        session
            .validate_for(intent)
            .map_err(|_| CloudBackendError::new(CloudBackendErrorKind::InvalidRequest))?;
        let mut state = self
            .state
            .lock()
            .expect("upload backend mutex should not be poisoned");
        state.commit_calls += 1;
        let plan = state
            .commit_plans
            .pop_front()
            .unwrap_or(CommitPlan::Committed);
        drop(state);
        plan_outcome(plan, intent)
    }

    async fn reconcile_upload(
        &self,
        intent: &ContentUploadIntent,
    ) -> BackendResult<MutationRemoteOutcome> {
        let mut state = self
            .state
            .lock()
            .expect("upload backend mutex should not be poisoned");
        state.reconcile_calls += 1;
        let plan = state
            .reconcile_plans
            .pop_front()
            .unwrap_or(CommitPlan::Committed);
        drop(state);
        plan_outcome(plan, intent)
    }
}

#[path = "contract_upload_runner/fencing.rs"]
mod fencing;
#[path = "contract_upload_runner/recovery.rs"]
mod recovery;
#[path = "contract_upload_runner/uploads.rs"]
mod uploads;
