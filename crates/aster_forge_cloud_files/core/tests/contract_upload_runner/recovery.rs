//! Recovery after a lost store return and idempotent remote commit retries.

use super::*;

#[tokio::test]
async fn every_runner_store_transition_recovers_after_a_lost_persist_return() {
    let fixture = SyntheticBackend::full();
    let bytes = Bytes::from_static(b"abcdefgh");
    let intent = intent(&fixture, &bytes);
    let store = MemoryContentStorageStore::default();
    prepare_store(&store, &intent).await;
    let source = MemorySnapshotReader::new(bytes);
    let backend = ScriptedUploadBackend::default();
    let runner = ContentUploadRunner::new(4).expect("runner config should be valid");

    store
        .failures()
        .arm(FailurePoint::AfterContentUploadIntentPersistBeforeReturn);
    assert!(matches!(
        runner
            .submit(intent.clone(), generation(1), &store, &backend, &source,)
            .await,
        Err(ContentUploadRunError::Store(_))
    ));
    assert_eq!(
        store
            .load_content_upload(intent.operation_id())
            .await
            .expect("upload load should succeed")
            .expect("intent should be durable")
            .state(),
        ContentUploadState::IntentPersisted
    );

    for (failure, expected_state) in [
        (
            FailurePoint::AfterContentUploadCheckpointPersistBeforeReturn,
            ContentUploadState::Uploading,
        ),
        (
            FailurePoint::AfterContentUploadRemoteCommitPersistBeforeReturn,
            ContentUploadState::RemoteCommitting,
        ),
        (
            FailurePoint::AfterContentUploadOutcomePersistBeforeReturn,
            ContentUploadState::RemoteOutcomeKnown,
        ),
        (
            FailurePoint::AfterContentUploadMetadataPersistBeforeReturn,
            ContentUploadState::MetadataReconciled,
        ),
        (
            FailurePoint::AfterContentUploadCompletionPersistBeforeReturn,
            ContentUploadState::Completed,
        ),
    ] {
        store.failures().arm(failure);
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
            Err(ContentUploadRunError::Store(_))
        ));
        assert_eq!(
            store
                .load_content_upload(intent.operation_id())
                .await
                .expect("upload load should succeed")
                .expect("upload record should exist")
                .state(),
            expected_state
        );
    }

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
            .expect("completed marker replay should succeed"),
        ContentUploadRunOutcome::Completed
    );
    let state = backend
        .state
        .lock()
        .expect("upload backend mutex should not be poisoned");
    assert_eq!(
        state
            .chunks
            .iter()
            .map(|(offset, _)| *offset)
            .collect::<Vec<_>>(),
        vec![0, 4]
    );
}

#[tokio::test]
async fn remote_commit_failure_retries_idempotently_from_remote_committing() {
    let fixture = SyntheticBackend::full();
    let bytes = Bytes::from_static(b"commit-retry");
    let intent = intent(&fixture, &bytes);
    let store = MemoryContentStorageStore::default();
    prepare_store(&store, &intent).await;
    let source = MemorySnapshotReader::new(bytes);
    let backend = ScriptedUploadBackend::default();
    backend.set_commit_plans([CommitPlan::Fail, CommitPlan::Committed]);
    let runner = ContentUploadRunner::new(64).expect("runner config should be valid");

    assert!(matches!(
        runner
            .submit(intent.clone(), generation(1), &store, &backend, &source,)
            .await,
        Err(ContentUploadRunError::Backend(_))
    ));
    assert_eq!(
        store
            .load_content_upload(intent.operation_id())
            .await
            .expect("upload load should succeed")
            .expect("upload record should exist")
            .state(),
        ContentUploadState::RemoteCommitting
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
            .expect("commit retry should complete"),
        ContentUploadRunOutcome::Completed
    ));
    assert_eq!(
        backend
            .state
            .lock()
            .expect("upload backend mutex should not be poisoned")
            .commit_calls,
        2
    );
}
