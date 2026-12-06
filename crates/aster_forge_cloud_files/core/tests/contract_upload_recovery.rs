//! Upload recovery boundary contracts across revisions, generations, and idempotency keys.

mod support;

use aster_forge_cloud_files_core::{
    BackendResult, CloudContentMetadata, CloudContentUploadBackend, CloudFilesStoreErrorKind,
    CloudItem, CloudItemId, CloudItemKey, CloudNamespaceId, CloudRootId, CloudScope,
    ContentCacheKey, ContentEvictionBegin, ContentEvictionBlocker, ContentEvictionIntent,
    ContentEvictionOperationId, ContentEvictionTarget, ContentLeaseId, ContentRevision,
    ContentStorageEntry, ContentStorageMode, ContentStorageStore, ContentUploadChunk,
    ContentUploadChunkAck, ContentUploadIntent, ContentUploadSession, ContentUploadSessionId,
    ContentUploadState, ContentUploadStore, LocalContentGeneration, LocalContentReference,
    LocalContentSnapshot, MetadataRevision, MutationRemoteOutcome, OperationId,
    RemoteIdempotencyKey, SessionGeneration, StoreWriteStatus,
};
use async_trait::async_trait;
use bytes::Bytes;

use support::{
    SyntheticBackend, content_storage::MemoryContentStorageStore, failure_injection::FailurePoint,
};

fn revision(value: &str) -> ContentRevision {
    ContentRevision::from_slice(value.as_bytes()).expect("revision fixture should be valid")
}

fn generation(value: u64) -> SessionGeneration {
    SessionGeneration::new(value).expect("session generation fixture should be valid")
}

fn local_generation(value: u64) -> LocalContentGeneration {
    LocalContentGeneration::new(value).expect("local generation fixture should be valid")
}

fn operation_id(value: &str) -> OperationId {
    OperationId::new(value).expect("operation fixture should be valid")
}

fn remote_idempotency_key(value: &str) -> RemoteIdempotencyKey {
    RemoteIdempotencyKey::new(value).expect("idempotency fixture should be valid")
}

fn upload_session(value: &str, accepted_offset: u64) -> ContentUploadSession {
    ContentUploadSession::new(
        ContentUploadSessionId::new(value).expect("upload session fixture should be valid"),
        accepted_offset,
    )
}

fn cache_key(backend: &SyntheticBackend, value: &str) -> ContentCacheKey {
    ContentCacheKey::new(backend.moved_file().key().clone(), revision(value))
}

fn scoped_cache_key(namespace: &str, root: &str, item: &str, value: &str) -> ContentCacheKey {
    ContentCacheKey::new(
        CloudItemKey::new(
            CloudScope::new(
                CloudNamespaceId::new(namespace).expect("namespace fixture should be valid"),
                CloudRootId::new(root).expect("root fixture should be valid"),
            ),
            CloudItemId::new(item).expect("item fixture should be valid"),
        ),
        revision(value),
    )
}

fn snapshot(
    backend: &SyntheticBackend,
    generation: u64,
    reference: &str,
    size: u64,
) -> LocalContentSnapshot {
    LocalContentSnapshot::new(
        backend.moved_file().key().clone(),
        local_generation(generation),
        LocalContentReference::new(reference).expect("local reference fixture should be valid"),
        size,
        None,
    )
}

fn snapshot_for_key(
    key: CloudItemKey,
    generation: u64,
    reference: &str,
    size: u64,
) -> LocalContentSnapshot {
    LocalContentSnapshot::new(
        key,
        local_generation(generation),
        LocalContentReference::new(reference).expect("local reference fixture should be valid"),
        size,
        None,
    )
}

fn upload_intent(
    operation: &str,
    key: ContentCacheKey,
    snapshot: LocalContentSnapshot,
) -> ContentUploadIntent {
    ContentUploadIntent::new(
        operation_id(operation),
        remote_idempotency_key(&format!("idempotency-{operation}")),
        key,
        snapshot,
        ContentLeaseId::new(format!("lease-{operation}"))
            .expect("upload lease fixture should be valid"),
        generation(1),
    )
    .expect("upload intent should be valid")
}

fn upload_intent_with_ids(
    operation: &str,
    idempotency: &str,
    lease: &str,
    key: ContentCacheKey,
    snapshot: LocalContentSnapshot,
) -> ContentUploadIntent {
    ContentUploadIntent::new(
        operation_id(operation),
        remote_idempotency_key(idempotency),
        key,
        snapshot,
        ContentLeaseId::new(lease).expect("upload lease fixture should be valid"),
        generation(1),
    )
    .expect("upload intent should be valid")
}

fn uploaded_item(backend: &SyntheticBackend, revision_value: &str, size: u64) -> CloudItem {
    let current = backend.moved_file();
    CloudItem::file(
        current.key().clone(),
        current
            .parent_id()
            .expect("synthetic file should have a parent")
            .clone(),
        current.name(),
        MetadataRevision::from_slice(format!("metadata-{revision_value}").as_bytes())
            .expect("metadata revision fixture should be valid"),
        CloudContentMetadata::new(revision(revision_value), None, size),
    )
    .expect("uploaded item fixture should be valid")
}

async fn create_dirty_entry(
    store: &MemoryContentStorageStore,
    key: ContentCacheKey,
    snapshot: LocalContentSnapshot,
) {
    store.activate_content_upload_generation(key.item_key().scope().clone(), generation(1));
    store
        .create_content_entry(ContentStorageEntry::new(
            key.clone(),
            ContentStorageMode::ProviderManaged,
            snapshot.size(),
        ))
        .await
        .expect("content entry creation should succeed");
    store
        .mark_content_dirty(&key, snapshot)
        .await
        .expect("dirty snapshot should be recorded");
}

#[derive(Debug, Default)]
struct SyntheticUploadBackend;

#[async_trait]
impl CloudContentUploadBackend for SyntheticUploadBackend {
    async fn start_upload(
        &self,
        _intent: &ContentUploadIntent,
    ) -> BackendResult<ContentUploadSession> {
        Ok(upload_session("synthetic-upload", 0))
    }

    async fn upload_chunk(
        &self,
        intent: &ContentUploadIntent,
        chunk: &ContentUploadChunk,
    ) -> BackendResult<ContentUploadChunkAck> {
        let session = upload_session("synthetic-upload", chunk.offset());
        chunk
            .validate_for(intent, &session)
            .expect("synthetic upload chunk should satisfy the request contract");
        Ok(ContentUploadChunkAck::new(
            chunk.session_id().clone(),
            chunk.end_exclusive(),
        ))
    }

    async fn reconcile_upload_chunk(
        &self,
        intent: &ContentUploadIntent,
        session: &ContentUploadSession,
        chunk: &ContentUploadChunk,
    ) -> BackendResult<ContentUploadChunkAck> {
        chunk
            .validate_for(intent, session)
            .expect("synthetic upload chunk should satisfy the recovery contract");
        Ok(ContentUploadChunkAck::new(
            chunk.session_id().clone(),
            chunk.end_exclusive(),
        ))
    }

    async fn commit_upload(
        &self,
        intent: &ContentUploadIntent,
        _session: &ContentUploadSession,
    ) -> BackendResult<MutationRemoteOutcome> {
        let fixture = SyntheticBackend::full();
        Ok(MutationRemoteOutcome::Committed {
            item: Some(uploaded_item(
                &fixture,
                "synthetic-committed",
                intent.snapshot().size(),
            )),
        })
    }

    async fn reconcile_upload(
        &self,
        intent: &ContentUploadIntent,
    ) -> BackendResult<MutationRemoteOutcome> {
        let fixture = SyntheticBackend::full();
        Ok(MutationRemoteOutcome::AlreadyCommitted {
            item: Some(uploaded_item(
                &fixture,
                "synthetic-reconciled",
                intent.snapshot().size(),
            )),
        })
    }
}

#[path = "contract_upload_recovery/intents.rs"]
mod intents;
#[path = "contract_upload_recovery/reconciliation.rs"]
mod reconciliation;
#[path = "contract_upload_recovery/store.rs"]
mod store;
