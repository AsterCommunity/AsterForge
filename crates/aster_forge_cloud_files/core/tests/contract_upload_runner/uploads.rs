//! Chunked uploads, resumption, commit outcomes and source or backend failures.

use super::*;

#[test]
fn runner_rejects_zero_chunk_size_and_preserves_configured_value() {
    assert!(matches!(
        ContentUploadRunner::new(0),
        Err(CloudFilesCoreError::InvalidContentUploadTransition { .. })
    ));
    assert_eq!(
        ContentUploadRunner::new(4096)
            .expect("runner config should be valid")
            .chunk_size(),
        4096
    );
}

#[tokio::test]
async fn runner_uploads_exact_chunks_and_completes_metadata_and_lease() {
    let fixture = SyntheticBackend::full();
    let bytes = Bytes::from_static(b"abcdefghij");
    let intent = intent(&fixture, &bytes);
    let store = MemoryContentStorageStore::default();
    prepare_store(&store, &intent).await;
    let source = MemorySnapshotReader::new(bytes.clone());
    let backend = ScriptedUploadBackend::default();
    let runner = ContentUploadRunner::new(4).expect("runner config should be valid");

    let outcome = runner
        .submit(intent.clone(), generation(1), &store, &backend, &source)
        .await
        .expect("upload should complete");
    assert_eq!(outcome, ContentUploadRunOutcome::Completed);
    assert_eq!(source.reads(), vec![(0, 4), (4, 4), (8, 2)]);
    {
        let backend_state = backend
            .state
            .lock()
            .expect("upload backend mutex should not be poisoned");
        assert_eq!(backend_state.remote, bytes);
        assert_eq!(backend_state.start_calls, 1);
        assert_eq!(backend_state.commit_calls, 1);
    }
    let record = store
        .load_content_upload(intent.operation_id())
        .await
        .expect("upload load should succeed")
        .expect("upload record should exist");
    assert_eq!(record.state(), ContentUploadState::Completed);
    let entry = store
        .load_content_entry(intent.base_cache_key())
        .await
        .expect("entry load should succeed")
        .expect("entry should exist");
    assert!(!entry.is_dirty());
    assert_eq!(entry.lease_counts().upload, 0);
}

#[tokio::test]
async fn runner_reconciles_a_chunk_accepted_before_checkpoint() {
    let fixture = SyntheticBackend::full();
    let bytes = Bytes::from_static(b"replayed-chunk");
    let intent = intent(&fixture, &bytes);
    let store = MemoryContentStorageStore::default();
    prepare_store(&store, &intent).await;
    let source = MemorySnapshotReader::new(bytes);
    let backend = ScriptedUploadBackend::default();
    backend.conflict_chunk_once();

    assert_eq!(
        ContentUploadRunner::new(64)
            .expect("runner config should be valid")
            .submit(intent.clone(), generation(1), &store, &backend, &source)
            .await
            .expect("accepted chunk should be reconciled"),
        ContentUploadRunOutcome::Completed
    );
    let state = backend
        .state
        .lock()
        .expect("upload backend mutex should not be poisoned");
    assert_eq!(state.chunk_reconcile_calls, 1);
}

#[tokio::test]
async fn empty_snapshot_commits_without_source_reads_or_chunks() {
    let fixture = SyntheticBackend::full();
    let bytes = Bytes::new();
    let intent = intent(&fixture, &bytes);
    let store = MemoryContentStorageStore::default();
    prepare_store(&store, &intent).await;
    let source = MemorySnapshotReader::new(bytes);
    let backend = ScriptedUploadBackend::default();

    let outcome = ContentUploadRunner::new(3)
        .expect("runner config should be valid")
        .submit(intent, generation(1), &store, &backend, &source)
        .await
        .expect("empty upload should complete");
    assert_eq!(outcome, ContentUploadRunOutcome::Completed);
    assert_eq!(source.reads(), [] as [(u64, u64); 0]);
    let state = backend
        .state
        .lock()
        .expect("upload backend mutex should not be poisoned");
    assert_eq!(state.chunks, [] as [(u64, bytes::Bytes); 0]);
    assert_eq!(state.commit_calls, 1);
}

#[tokio::test]
async fn runner_resumes_from_durable_offset_without_starting_or_rereading_prefix() {
    let fixture = SyntheticBackend::full();
    let bytes = Bytes::from_static(b"abcdefghij");
    let intent = intent(&fixture, &bytes);
    let store = MemoryContentStorageStore::default();
    prepare_store(&store, &intent).await;
    store
        .persist_content_upload_intent(intent.clone(), generation(1))
        .await
        .expect("intent should persist");
    store
        .record_content_upload_session(
            intent.operation_id(),
            ContentUploadSession::new(
                ContentUploadSessionId::new("scripted-session")
                    .expect("session fixture should be valid"),
                4,
            ),
            generation(1),
        )
        .await
        .expect("checkpoint should persist");
    let source = MemorySnapshotReader::new(bytes.clone());
    let backend = ScriptedUploadBackend::with_remote(b"abcd");

    ContentUploadRunner::new(4)
        .expect("runner config should be valid")
        .resume(
            intent.operation_id(),
            generation(1),
            &store,
            &backend,
            &source,
        )
        .await
        .expect("resumed upload should complete");
    assert_eq!(source.reads(), vec![(4, 4), (8, 2)]);
    let state = backend
        .state
        .lock()
        .expect("upload backend mutex should not be poisoned");
    assert_eq!(state.start_calls, 0);
    assert_eq!(state.remote, bytes);
}

#[tokio::test]
async fn unknown_commit_stops_then_reconciles_without_reupload_or_recommit() {
    let fixture = SyntheticBackend::full();
    let bytes = Bytes::from_static(b"unknown");
    let intent = intent(&fixture, &bytes);
    let store = MemoryContentStorageStore::default();
    prepare_store(&store, &intent).await;
    let source = MemorySnapshotReader::new(bytes);
    let backend = ScriptedUploadBackend::default();
    backend.set_commit_plans([CommitPlan::Unknown]);
    backend.set_reconcile_plans([CommitPlan::Unknown, CommitPlan::Committed]);
    let runner = ContentUploadRunner::new(64).expect("runner config should be valid");

    assert_eq!(
        runner
            .submit(intent.clone(), generation(1), &store, &backend, &source,)
            .await
            .expect("unknown commit should be durable"),
        ContentUploadRunOutcome::RemoteOutcomePending
    );
    assert_eq!(
        runner
            .resume(
                intent.operation_id(),
                generation(1),
                &store,
                &backend,
                &source,
            )
            .await
            .expect("still-unknown reconcile should stop"),
        ContentUploadRunOutcome::RemoteOutcomePending
    );
    assert!(matches!(
        runner
            .resume(
                intent.operation_id(),
                generation(1),
                &store,
                &backend,
                &source,
            )
            .await
            .expect("known reconcile should complete"),
        ContentUploadRunOutcome::Completed
    ));
    let state = backend
        .state
        .lock()
        .expect("upload backend mutex should not be poisoned");
    assert_eq!(state.chunks.len(), 1);
    assert_eq!(state.commit_calls, 1);
    assert_eq!(state.reconcile_calls, 2);
}

#[tokio::test]
async fn unknown_recovery_rejects_a_store_status_without_durable_progress() {
    let fixture = SyntheticBackend::full();
    let bytes = Bytes::from_static(b"unknown-store-progress");
    let intent = intent(&fixture, &bytes);
    let store = MemoryContentStorageStore::default();
    prepare_store(&store, &intent).await;
    let source = MemorySnapshotReader::new(bytes);
    let backend = ScriptedUploadBackend::default();
    backend.set_commit_plans([CommitPlan::Unknown]);
    backend.set_reconcile_plans([CommitPlan::Unknown]);
    let runner = ContentUploadRunner::new(64).expect("runner config should be valid");

    assert_eq!(
        runner
            .submit(intent.clone(), generation(1), &store, &backend, &source,)
            .await
            .expect("unknown commit should be durable"),
        ContentUploadRunOutcome::RemoteOutcomePending
    );
    store.stall_next_content_upload_remote_outcome();

    assert!(matches!(
        runner
            .resume(
                intent.operation_id(),
                generation(1),
                &store,
                &backend,
                &source,
            )
            .await,
        Err(ContentUploadRunError::Contract(_))
    ));
}

#[tokio::test]
async fn precondition_failure_completes_but_preserves_dirty_snapshot() {
    let fixture = SyntheticBackend::full();
    let bytes = Bytes::from_static(b"conflict");
    let intent = intent(&fixture, &bytes);
    let store = MemoryContentStorageStore::default();
    prepare_store(&store, &intent).await;
    let source = MemorySnapshotReader::new(bytes);
    let backend = ScriptedUploadBackend::default();
    backend.set_commit_plans([CommitPlan::PreconditionFailed]);

    let outcome = ContentUploadRunner::new(64)
        .expect("runner config should be valid")
        .submit(intent.clone(), generation(1), &store, &backend, &source)
        .await
        .expect("precondition outcome should complete locally");
    assert_eq!(outcome, ContentUploadRunOutcome::Completed);
    assert_eq!(
        store
            .load_content_entry(intent.base_cache_key())
            .await
            .expect("entry load should succeed")
            .expect("entry should exist")
            .dirty_snapshot(),
        Some(intent.snapshot())
    );
}

#[tokio::test]
async fn source_backend_and_ack_failures_preserve_the_last_durable_checkpoint() {
    let fixture = SyntheticBackend::full();
    let bytes = Bytes::from_static(b"abcdefgh");

    for failure in ["source", "chunk", "ack"] {
        let intent = ContentUploadIntent::new(
            OperationId::new(format!("runner-{failure}")).expect("operation should be valid"),
            RemoteIdempotencyKey::new(format!("runner-{failure}"))
                .expect("idempotency should be valid"),
            cache_key(&fixture),
            snapshot(&fixture, &bytes),
            ContentLeaseId::new(format!("runner-{failure}")).expect("lease should be valid"),
            generation(1),
        )
        .expect("intent should be valid");
        let store = MemoryContentStorageStore::default();
        prepare_store(&store, &intent).await;
        let source = MemorySnapshotReader::new(bytes.clone());
        let backend = ScriptedUploadBackend::default();
        match failure {
            "source" => source.fail_once(),
            "chunk" => backend.fail_chunk_once(),
            "ack" => backend.bad_ack_once(),
            _ => unreachable!("failure fixture is exhaustive"),
        }
        let error = ContentUploadRunner::new(4)
            .expect("runner config should be valid")
            .submit(intent.clone(), generation(1), &store, &backend, &source)
            .await
            .expect_err("injected failure should stop the runner");
        match failure {
            "source" => assert!(matches!(error, ContentUploadRunError::Store(_))),
            "chunk" => assert!(matches!(error, ContentUploadRunError::Backend(_))),
            "ack" => assert!(matches!(error, ContentUploadRunError::Contract(_))),
            _ => unreachable!("failure fixture is exhaustive"),
        }
        let record = store
            .load_content_upload(intent.operation_id())
            .await
            .expect("upload load should succeed")
            .expect("upload record should exist");
        assert_eq!(record.state(), ContentUploadState::Uploading);
        assert_eq!(
            record
                .session()
                .expect("uploading record should have a session")
                .accepted_offset(),
            0
        );
    }
}

#[tokio::test]
async fn invalid_start_offset_and_partial_source_are_contract_failures() {
    let fixture = SyntheticBackend::full();
    let bytes = Bytes::from_static(b"abcdef");
    for failure in ["offset", "partial"] {
        let intent = ContentUploadIntent::new(
            OperationId::new(format!("invalid-{failure}")).expect("operation should be valid"),
            RemoteIdempotencyKey::new(format!("invalid-{failure}"))
                .expect("idempotency should be valid"),
            cache_key(&fixture),
            snapshot(&fixture, &bytes),
            ContentLeaseId::new(format!("invalid-{failure}")).expect("lease should be valid"),
            generation(1),
        )
        .expect("intent should be valid");
        let store = MemoryContentStorageStore::default();
        prepare_store(&store, &intent).await;
        let source = MemorySnapshotReader::new(bytes.clone());
        let backend = ScriptedUploadBackend::default();
        if failure == "offset" {
            backend.set_start_offset(7);
        } else {
            source.partial_once();
        }
        assert!(matches!(
            ContentUploadRunner::new(4)
                .expect("runner config should be valid")
                .submit(intent, generation(1), &store, &backend, &source)
                .await,
            Err(ContentUploadRunError::Contract(_))
        ));
    }
}

#[tokio::test]
async fn runner_rejects_a_store_status_that_makes_no_durable_progress() {
    let fixture = SyntheticBackend::full();
    let bytes = Bytes::from_static(b"stalled-store");
    let intent = intent(&fixture, &bytes);
    let store = MemoryContentStorageStore::default();
    prepare_store(&store, &intent).await;
    store.stall_next_content_upload_session();
    let source = MemorySnapshotReader::new(bytes);
    let backend = ScriptedUploadBackend::default();

    assert!(matches!(
        ContentUploadRunner::new(4)
            .expect("runner config should be valid")
            .submit(intent.clone(), generation(1), &store, &backend, &source,)
            .await,
        Err(ContentUploadRunError::Contract(_))
    ));
    assert_eq!(
        store
            .load_content_upload(intent.operation_id())
            .await
            .expect("upload load should succeed")
            .expect("upload record should exist")
            .state(),
        ContentUploadState::IntentPersisted
    );
}
