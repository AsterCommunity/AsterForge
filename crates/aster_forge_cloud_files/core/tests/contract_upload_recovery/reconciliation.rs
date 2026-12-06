//! Unknown commits, stale completions, preconditions and lost returns.

use super::*;

#[tokio::test]
async fn remote_commit_unknown_is_reconciled_without_reuploading_bytes() {
    let backend = SyntheticBackend::full();
    let store = MemoryContentStorageStore::default();
    let key = cache_key(&backend, "unknown-upload-v1");
    let source = snapshot(&backend, 1, "unknown-source", 8);
    create_dirty_entry(&store, key.clone(), source.clone()).await;
    let intent = upload_intent("unknown-upload", key.clone(), source);
    let operation = intent.operation_id().clone();
    store
        .persist_content_upload_intent(intent, generation(1))
        .await
        .expect("upload intent should persist");
    store
        .record_content_upload_session(
            &operation,
            upload_session("unknown-session", 8),
            generation(1),
        )
        .await
        .expect("complete checkpoint should persist");
    store
        .begin_content_upload_remote_commit(&operation, generation(1))
        .await
        .expect("remote commit marker should persist");
    store
        .record_content_upload_remote_outcome(
            &operation,
            MutationRemoteOutcome::RemoteOutcomeUnknown,
            generation(1),
        )
        .await
        .expect("unknown outcome should persist");
    assert_eq!(
        store
            .load_content_upload(&operation)
            .await
            .expect("upload load should succeed")
            .expect("upload should exist")
            .state(),
        ContentUploadState::RemoteOutcomeUnknown
    );

    store
        .record_content_upload_remote_outcome(
            &operation,
            MutationRemoteOutcome::AlreadyCommitted {
                item: Some(uploaded_item(&backend, "unknown-reconciled", 8)),
            },
            generation(1),
        )
        .await
        .expect("status reconciliation should prove existing commit");
    store
        .reconcile_content_upload_metadata(&operation, generation(1))
        .await
        .expect("known outcome should reconcile metadata");
    assert!(
        !store
            .load_content_entry(&key)
            .await
            .expect("entry load should succeed")
            .expect("entry should exist")
            .is_dirty()
    );
}

#[tokio::test]
async fn stale_upload_completion_never_clears_a_newer_local_generation() {
    let backend = SyntheticBackend::full();
    let store = MemoryContentStorageStore::default();
    let key = cache_key(&backend, "stale-completion-v1");
    let first = snapshot(&backend, 1, "snapshot-1", 8);
    create_dirty_entry(&store, key.clone(), first.clone()).await;
    let intent = upload_intent("stale-completion", key.clone(), first);
    let operation = intent.operation_id().clone();
    store
        .persist_content_upload_intent(intent, generation(1))
        .await
        .expect("first upload intent should persist");
    store
        .record_content_upload_session(
            &operation,
            upload_session("stale-session", 8),
            generation(1),
        )
        .await
        .expect("complete checkpoint should persist");
    store
        .begin_content_upload_remote_commit(&operation, generation(1))
        .await
        .expect("remote commit should begin");
    store
        .record_content_upload_remote_outcome(
            &operation,
            MutationRemoteOutcome::Committed {
                item: Some(uploaded_item(&backend, "stale-committed", 8)),
            },
            generation(1),
        )
        .await
        .expect("remote outcome should persist");

    let newer = snapshot(&backend, 2, "snapshot-2", 8);
    store
        .mark_content_dirty(&key, newer.clone())
        .await
        .expect("newer local write should supersede the uploading snapshot");
    assert_eq!(
        store
            .reconcile_content_upload_metadata(&operation, generation(1))
            .await
            .expect("stale completion should be recorded but fenced"),
        StoreWriteStatus::Fenced
    );
    let entry = store
        .load_content_entry(&key)
        .await
        .expect("entry load should succeed")
        .expect("entry should exist");
    assert_eq!(entry.dirty_snapshot(), Some(&newer));
}

#[tokio::test]
async fn precondition_failure_keeps_local_content_dirty_for_conflict_policy() {
    let backend = SyntheticBackend::full();
    let store = MemoryContentStorageStore::default();
    let key = cache_key(&backend, "precondition-v1");
    let source = snapshot(&backend, 1, "precondition-source", 8);
    create_dirty_entry(&store, key.clone(), source.clone()).await;
    let intent = upload_intent("precondition", key.clone(), source.clone());
    let operation = intent.operation_id().clone();
    store
        .persist_content_upload_intent(intent, generation(1))
        .await
        .expect("upload intent should persist");
    store
        .record_content_upload_session(
            &operation,
            upload_session("precondition-session", 8),
            generation(1),
        )
        .await
        .expect("complete checkpoint should persist");
    store
        .begin_content_upload_remote_commit(&operation, generation(1))
        .await
        .expect("remote commit should begin");
    store
        .record_content_upload_remote_outcome(
            &operation,
            MutationRemoteOutcome::PreconditionFailed {
                metadata_revision: None,
                content_revision: Some(revision("remote-newer")),
            },
            generation(1),
        )
        .await
        .expect("precondition outcome should persist");
    store
        .reconcile_content_upload_metadata(&operation, generation(1))
        .await
        .expect("conflict metadata should reconcile without dropping local bytes");
    assert_eq!(
        store
            .load_content_entry(&key)
            .await
            .expect("entry load should succeed")
            .expect("entry should exist")
            .dirty_snapshot(),
        Some(&source)
    );
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "the recovery contract verifies lost-return idempotency at every persisted upload transition"
)]
async fn every_upload_persisted_transition_is_idempotent_after_lost_return() {
    let backend = SyntheticBackend::full();
    let store = MemoryContentStorageStore::default();
    let key = cache_key(&backend, "lost-upload-v1");
    let source = snapshot(&backend, 1, "lost-upload-source", 8);
    create_dirty_entry(&store, key, source.clone()).await;
    let intent = upload_intent("lost-upload", cache_key(&backend, "lost-upload-v1"), source);
    let operation = intent.operation_id().clone();

    store
        .failures()
        .arm(FailurePoint::AfterContentUploadIntentPersistBeforeReturn);
    store
        .persist_content_upload_intent(intent.clone(), generation(1))
        .await
        .expect_err("intent return should be lost");
    assert_eq!(
        store
            .persist_content_upload_intent(intent, generation(1))
            .await
            .expect("intent retry should find durable state"),
        StoreWriteStatus::AlreadyApplied
    );

    let session = upload_session("lost-upload-session", 8);
    store
        .failures()
        .arm(FailurePoint::AfterContentUploadCheckpointPersistBeforeReturn);
    store
        .record_content_upload_session(&operation, session.clone(), generation(1))
        .await
        .expect_err("checkpoint return should be lost");
    assert_eq!(
        store
            .record_content_upload_session(&operation, session, generation(1))
            .await
            .expect("checkpoint retry should be idempotent"),
        StoreWriteStatus::AlreadyApplied
    );

    store
        .failures()
        .arm(FailurePoint::AfterContentUploadRemoteCommitPersistBeforeReturn);
    store
        .begin_content_upload_remote_commit(&operation, generation(1))
        .await
        .expect_err("remote commit marker return should be lost");
    assert_eq!(
        store
            .begin_content_upload_remote_commit(&operation, generation(1))
            .await
            .expect("remote commit marker retry should be idempotent"),
        StoreWriteStatus::AlreadyApplied
    );

    let outcome = MutationRemoteOutcome::Committed {
        item: Some(uploaded_item(&backend, "lost-committed", 8)),
    };
    store
        .failures()
        .arm(FailurePoint::AfterContentUploadOutcomePersistBeforeReturn);
    store
        .record_content_upload_remote_outcome(&operation, outcome.clone(), generation(1))
        .await
        .expect_err("outcome return should be lost");
    assert_eq!(
        store
            .record_content_upload_remote_outcome(&operation, outcome, generation(1))
            .await
            .expect("outcome retry should be idempotent"),
        StoreWriteStatus::AlreadyApplied
    );

    store
        .failures()
        .arm(FailurePoint::AfterContentUploadMetadataPersistBeforeReturn);
    store
        .reconcile_content_upload_metadata(&operation, generation(1))
        .await
        .expect_err("metadata return should be lost");
    assert_eq!(
        store
            .reconcile_content_upload_metadata(&operation, generation(1))
            .await
            .expect("metadata retry should be idempotent"),
        StoreWriteStatus::AlreadyApplied
    );

    store
        .failures()
        .arm(FailurePoint::AfterContentUploadCompletionPersistBeforeReturn);
    store
        .complete_content_upload(&operation, generation(1))
        .await
        .expect_err("completion return should be lost");
    assert_eq!(
        store
            .complete_content_upload(&operation, generation(1))
            .await
            .expect("completion retry should be idempotent"),
        StoreWriteStatus::AlreadyApplied
    );
    assert_eq!(
        store
            .collect_upload_backlog(backend.scope())
            .await
            .expect("recovery scan should succeed"),
        [] as [aster_forge_cloud_files_core::ContentUploadRecord; 0]
    );
}
