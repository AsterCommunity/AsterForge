//! Store validation, idempotency conflicts, concurrent leases and recovery listing.

use super::*;

#[tokio::test]
async fn upload_store_rejects_missing_stale_and_conflicting_dirty_snapshots() {
    let backend = SyntheticBackend::full();
    let store = MemoryContentStorageStore::default();
    let clean_key = cache_key(&backend, "clean-v1");
    store
        .create_content_entry(ContentStorageEntry::new(
            clean_key.clone(),
            ContentStorageMode::ProviderManaged,
            8,
        ))
        .await
        .expect("clean entry should be created");
    store.activate_content_upload_generation(clean_key.item_key().scope().clone(), generation(1));
    assert_eq!(
        store
            .persist_content_upload_intent(
                upload_intent("clean", clean_key, snapshot(&backend, 1, "clean-source", 8),),
                generation(1)
            )
            .await
            .expect_err("upload without dirty state should fail")
            .kind(),
        CloudFilesStoreErrorKind::InvalidTransition
    );

    let key = cache_key(&backend, "dirty-conflict-v1");
    let current = snapshot(&backend, 2, "current-source", 8);
    create_dirty_entry(&store, key.clone(), current).await;
    assert_eq!(
        store
            .persist_content_upload_intent(
                upload_intent(
                    "stale",
                    key.clone(),
                    snapshot(&backend, 1, "stale-source", 8),
                ),
                generation(1)
            )
            .await
            .expect("stale generation should be fenced"),
        StoreWriteStatus::Fenced
    );
    assert_eq!(
        store
            .persist_content_upload_intent(
                upload_intent(
                    "same-generation-different-bytes",
                    key,
                    snapshot(&backend, 2, "different-source", 8),
                ),
                generation(1)
            )
            .await
            .expect_err("different snapshot for current generation should conflict")
            .kind(),
        CloudFilesStoreErrorKind::Conflict
    );
}

#[tokio::test]
async fn upload_operation_idempotency_and_lease_id_conflicts_are_distinct() {
    let backend = SyntheticBackend::full();
    let store = MemoryContentStorageStore::default();
    let key = cache_key(&backend, "identity-conflicts-v1");
    let source = snapshot(&backend, 1, "identity-source", 8);
    create_dirty_entry(&store, key.clone(), source.clone()).await;
    let original = upload_intent_with_ids(
        "operation-a",
        "idempotency-a",
        "lease-a",
        key.clone(),
        source.clone(),
    );
    assert_eq!(
        store
            .persist_content_upload_intent(original.clone(), generation(1))
            .await
            .expect("first intent should persist"),
        StoreWriteStatus::Applied
    );
    assert_eq!(
        store
            .persist_content_upload_intent(original, generation(1))
            .await
            .expect("same intent should be idempotent"),
        StoreWriteStatus::AlreadyApplied
    );
    assert_eq!(
        store
            .persist_content_upload_intent(
                upload_intent_with_ids(
                    "operation-a",
                    "idempotency-other",
                    "lease-other",
                    key.clone(),
                    source.clone(),
                ),
                generation(1)
            )
            .await
            .expect_err("same operation id with another intent should conflict")
            .kind(),
        CloudFilesStoreErrorKind::Conflict
    );
    assert_eq!(
        store
            .persist_content_upload_intent(
                upload_intent_with_ids(
                    "operation-b",
                    "idempotency-a",
                    "lease-b",
                    key.clone(),
                    source.clone(),
                ),
                generation(1)
            )
            .await
            .expect_err("reused idempotency key should conflict")
            .kind(),
        CloudFilesStoreErrorKind::Conflict
    );
    assert_eq!(
        store
            .persist_content_upload_intent(
                upload_intent_with_ids("operation-c", "idempotency-c", "lease-a", key, source,),
                generation(1)
            )
            .await
            .expect_err("reused lease id should conflict")
            .kind(),
        CloudFilesStoreErrorKind::Conflict
    );
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "the concurrency contract keeps both upload lease lifecycles visible in one scenario"
)]
async fn concurrent_uploads_hold_independent_leases_until_each_completion() {
    let backend = SyntheticBackend::full();
    let store = MemoryContentStorageStore::default();
    let key = cache_key(&backend, "concurrent-v1");
    let source = snapshot(&backend, 1, "concurrent-source", 8);
    create_dirty_entry(&store, key.clone(), source.clone()).await;
    let first = upload_intent_with_ids(
        "upload-a",
        "idempotency-a",
        "lease-a",
        key.clone(),
        source.clone(),
    );
    let second = upload_intent_with_ids(
        "upload-b",
        "idempotency-b",
        "lease-b",
        key.clone(),
        source.clone(),
    );
    for intent in [first.clone(), second.clone()] {
        store
            .persist_content_upload_intent(intent, generation(1))
            .await
            .expect("upload intent should persist");
    }
    assert_eq!(
        store
            .load_content_entry(&key)
            .await
            .expect("entry load should succeed")
            .expect("entry should exist")
            .lease_counts()
            .upload,
        2
    );

    for intent in [&first, &second] {
        store
            .record_content_upload_session(
                intent.operation_id(),
                upload_session(&format!("session-{}", intent.operation_id().as_str()), 8),
                generation(1),
            )
            .await
            .expect("session should persist");
        store
            .begin_content_upload_remote_commit(intent.operation_id(), generation(1))
            .await
            .expect("remote commit should begin");
        store
            .record_content_upload_remote_outcome(
                intent.operation_id(),
                MutationRemoteOutcome::PreconditionFailed {
                    metadata_revision: None,
                    content_revision: None,
                },
                generation(1),
            )
            .await
            .expect("precondition outcome should persist");
        store
            .reconcile_content_upload_metadata(intent.operation_id(), generation(1))
            .await
            .expect("metadata should reconcile");
    }

    store
        .complete_content_upload(first.operation_id(), generation(1))
        .await
        .expect("first upload should complete");
    let after_first = store
        .load_content_entry(&key)
        .await
        .expect("entry load should succeed")
        .expect("entry should exist");
    assert_eq!(after_first.lease_counts().upload, 1);
    assert!(after_first.is_dirty());
    assert_eq!(
        store
            .begin_content_eviction(ContentEvictionIntent::new(
                ContentEvictionOperationId::new("still-uploading")
                    .expect("operation fixture should be valid"),
                key.clone(),
                ContentEvictionTarget::ProviderCache,
                generation(1),
            ))
            .await
            .expect("eviction decision should succeed"),
        ContentEvictionBegin::Blocked {
            blockers: vec![
                ContentEvictionBlocker::Dirty,
                ContentEvictionBlocker::UploadLease,
            ]
        }
    );
    store
        .complete_content_upload(second.operation_id(), generation(1))
        .await
        .expect("second upload should complete");
    assert_eq!(
        store
            .load_content_entry(&key)
            .await
            .expect("entry load should succeed")
            .expect("entry should exist")
            .lease_counts()
            .upload,
        0
    );
}

#[tokio::test]
async fn upload_recovery_is_scope_filtered_sorted_and_excludes_completed_records() {
    let backend = SyntheticBackend::full();
    let store = MemoryContentStorageStore::default();
    let key = cache_key(&backend, "recovery-v1");
    let source = snapshot(&backend, 1, "recovery-source", 8);
    create_dirty_entry(&store, key.clone(), source.clone()).await;
    for operation in ["z-upload", "a-upload"] {
        store
            .persist_content_upload_intent(
                upload_intent_with_ids(
                    operation,
                    &format!("idem-{operation}"),
                    &format!("lease-{operation}"),
                    key.clone(),
                    source.clone(),
                ),
                generation(1),
            )
            .await
            .expect("upload intent should persist");
    }
    let other_key = scoped_cache_key("other-namespace", "other-root", "other-file", "other-v1");
    let other_source =
        snapshot_for_key(other_key.item_key().clone(), 1, "other-recovery-source", 8);
    create_dirty_entry(&store, other_key.clone(), other_source.clone()).await;
    store
        .persist_content_upload_intent(
            upload_intent_with_ids(
                "m-other-upload",
                "idem-other-upload",
                "lease-other-upload",
                other_key.clone(),
                other_source,
            ),
            generation(1),
        )
        .await
        .expect("other-scope upload intent should persist");
    assert_eq!(
        store
            .collect_upload_backlog(backend.scope())
            .await
            .expect("recovery scan should succeed")
            .iter()
            .map(|record| record.intent().operation_id().as_str())
            .collect::<Vec<_>>(),
        vec!["a-upload", "z-upload"]
    );
    assert_eq!(
        store
            .collect_upload_backlog(other_key.item_key().scope())
            .await
            .expect("other-scope recovery scan should succeed")
            .iter()
            .map(|record| record.intent().operation_id().as_str())
            .collect::<Vec<_>>(),
        vec!["m-other-upload"]
    );

    let completed = operation_id("a-upload");
    store
        .record_content_upload_session(
            &completed,
            upload_session("completed-session", 8),
            generation(1),
        )
        .await
        .expect("session should persist");
    store
        .begin_content_upload_remote_commit(&completed, generation(1))
        .await
        .expect("remote commit should begin");
    store
        .record_content_upload_remote_outcome(
            &completed,
            MutationRemoteOutcome::PreconditionFailed {
                metadata_revision: None,
                content_revision: None,
            },
            generation(1),
        )
        .await
        .expect("outcome should persist");
    store
        .reconcile_content_upload_metadata(&completed, generation(1))
        .await
        .expect("metadata should reconcile");
    store
        .complete_content_upload(&completed, generation(1))
        .await
        .expect("upload should complete");
    assert_eq!(
        store
            .collect_upload_backlog(backend.scope())
            .await
            .expect("recovery scan should succeed")
            .iter()
            .map(|record| record.intent().operation_id().as_str())
            .collect::<Vec<_>>(),
        vec!["z-upload"]
    );
}
