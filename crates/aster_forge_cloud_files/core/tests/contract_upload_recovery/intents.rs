//! Upload requests, intents, checkpoints and commit outcomes.

use super::*;

#[test]
fn local_content_generation_zero_is_reserved() {
    assert!(LocalContentGeneration::new(0).is_err());
}

#[tokio::test]
async fn upload_backend_requests_bind_chunks_to_immutable_generation_and_exact_ack() {
    let fixture = SyntheticBackend::full();
    let key = cache_key(&fixture, "backend-upload-v1");
    let source = snapshot(&fixture, 3, "snapshot-3", 8);
    let intent = upload_intent("backend-upload", key, source.clone());
    let backend: &dyn CloudContentUploadBackend = &SyntheticUploadBackend;
    let session = backend
        .start_upload(&intent)
        .await
        .expect("upload session should start");
    session
        .validate_for(&intent)
        .expect("backend session should remain within the immutable snapshot");
    let chunk = ContentUploadChunk::new(
        session.id().clone(),
        source.generation(),
        0,
        Bytes::from_static(b"12345678"),
        source.size(),
    )
    .expect("upload chunk should be valid");
    chunk
        .validate_for(&intent, &session)
        .expect("chunk should continue the exact immutable upload session");
    let ack = backend
        .upload_chunk(&intent, &chunk)
        .await
        .expect("chunk upload should succeed");
    ack.validate_for(&chunk)
        .expect("backend acknowledgement should match the exact chunk");
    assert_eq!(ack.accepted_offset(), 8);

    let wrong_ack = ContentUploadChunkAck::new(session.id().clone(), 7);
    assert!(wrong_ack.validate_for(&chunk).is_err());
    assert!(
        ContentUploadChunk::new(
            session.id().clone(),
            source.generation(),
            8,
            Bytes::from_static(b"x"),
            source.size(),
        )
        .is_err()
    );
}

#[tokio::test]
async fn upload_intent_requires_current_dirty_snapshot_and_holds_eviction_lease() {
    let backend = SyntheticBackend::full();
    let store = MemoryContentStorageStore::default();
    let key = cache_key(&backend, "upload-lease-v1");
    let source = snapshot(&backend, 1, "snapshot-1", 8);
    create_dirty_entry(&store, key.clone(), source.clone()).await;
    let intent = upload_intent("upload-lease", key.clone(), source);
    store
        .persist_content_upload_intent(intent, generation(1))
        .await
        .expect("upload intent should persist");

    assert_eq!(
        store
            .begin_content_eviction(ContentEvictionIntent::new(
                ContentEvictionOperationId::new("upload-blocked-eviction")
                    .expect("eviction operation should be valid"),
                key,
                ContentEvictionTarget::ProviderCache,
                generation(1),
            ))
            .await
            .expect("blocked eviction should return a decision"),
        ContentEvictionBegin::Blocked {
            blockers: vec![
                ContentEvictionBlocker::Dirty,
                ContentEvictionBlocker::UploadLease,
            ]
        }
    );
}

#[tokio::test]
async fn resumable_checkpoint_is_monotonic_and_commit_requires_complete_snapshot() {
    let backend = SyntheticBackend::full();
    let store = MemoryContentStorageStore::default();
    let key = cache_key(&backend, "checkpoint-v1");
    let source = snapshot(&backend, 1, "checkpoint-source", 8);
    create_dirty_entry(&store, key.clone(), source.clone()).await;
    let intent = upload_intent("checkpoint", key, source);
    let operation = intent.operation_id().clone();
    store
        .persist_content_upload_intent(intent, generation(1))
        .await
        .expect("upload intent should persist");
    store
        .record_content_upload_session(&operation, upload_session("session-1", 4), generation(1))
        .await
        .expect("first checkpoint should persist");
    let error = store
        .begin_content_upload_remote_commit(&operation, generation(1))
        .await
        .expect_err("partial upload must not start remote commit");
    assert_eq!(error.kind(), CloudFilesStoreErrorKind::InvalidTransition);
    assert_eq!(
        store
            .record_content_upload_session(
                &operation,
                upload_session("session-1", 2),
                generation(1)
            )
            .await
            .expect("stale checkpoint should be fenced"),
        StoreWriteStatus::Fenced
    );
    assert_eq!(
        store
            .record_content_upload_session(
                &operation,
                upload_session("session-1", 8),
                generation(1)
            )
            .await
            .expect("complete checkpoint should advance"),
        StoreWriteStatus::Applied
    );
    assert_eq!(
        store
            .begin_content_upload_remote_commit(&operation, generation(1))
            .await
            .expect("complete upload may start remote commit"),
        StoreWriteStatus::Applied
    );
}

#[tokio::test]
async fn committed_upload_outcome_requires_current_item_metadata() {
    let backend = SyntheticBackend::full();
    let store = MemoryContentStorageStore::default();
    let key = cache_key(&backend, "missing-item-v1");
    let source = snapshot(&backend, 1, "missing-item-source", 8);
    create_dirty_entry(&store, key.clone(), source.clone()).await;
    let intent = upload_intent("missing-item", key, source);
    let operation = intent.operation_id().clone();
    store
        .persist_content_upload_intent(intent, generation(1))
        .await
        .expect("upload intent should persist");
    store
        .record_content_upload_session(
            &operation,
            upload_session("missing-item-session", 8),
            generation(1),
        )
        .await
        .expect("complete checkpoint should persist");
    store
        .begin_content_upload_remote_commit(&operation, generation(1))
        .await
        .expect("remote commit should begin");
    let error = store
        .record_content_upload_remote_outcome(
            &operation,
            MutationRemoteOutcome::Committed { item: None },
            generation(1),
        )
        .await
        .expect_err("upload commit must return the current revision-bearing item");
    assert_eq!(error.kind(), CloudFilesStoreErrorKind::InvalidTransition);
}
