// Namespace mutation runner reconciliation and durable remote overlays, included by
// `namespace_tests.rs` inside its `remote` module.

use super::*;

#[tokio::test]
async fn namespace_mutation_runner_reconciles_create_rename_and_delete_idempotently() {
    let (_directory_guard, directory) = test_directory("runner");
    fs::create_dir_all(&directory).unwrap();
    let generation = SessionGeneration::new(1).unwrap();
    let (engine, store, _) = activate(Some(&directory), generation).await;
    let backend = MemoryRemoteMutationBackend::new(store.clone(), Some(&directory)).unwrap();
    let created = engine
        .create_directory(LINUX_ROOT_INODE, "remote-dir", 0o755, 0)
        .await
        .unwrap();
    let create_operation = lock(&store.state)
        .namespace_items
        .get(created.key())
        .unwrap()
        .mutation_intent()
        .operation_id()
        .clone();
    assert_eq!(
        MutationRunner
            .resume(&create_operation, generation, &*store, &backend)
            .await
            .unwrap(),
        MutationRunOutcome::Completed
    );
    assert_eq!(
        MutationRunner
            .resume(&create_operation, generation, &*store, &backend)
            .await
            .unwrap(),
        MutationRunOutcome::Completed
    );

    engine
        .rename(
            LINUX_ROOT_INODE,
            "remote-dir",
            LINUX_ROOT_INODE,
            "renamed-remote-dir",
            LinuxRenameMode::Replace,
        )
        .await
        .unwrap();
    let rename_operation = lock(&store.state)
        .namespace_items
        .get(created.key())
        .unwrap()
        .mutation_intent()
        .operation_id()
        .clone();
    assert_eq!(
        MutationRunner
            .resume(&rename_operation, generation, &*store, &backend)
            .await
            .unwrap(),
        MutationRunOutcome::Completed
    );
    assert_eq!(
        lock(&backend.state)
            .items
            .get(created.key())
            .unwrap()
            .name(),
        "renamed-remote-dir"
    );

    engine
        .remove(
            LINUX_ROOT_INODE,
            "renamed-remote-dir",
            LinuxNodeKind::Directory,
        )
        .await
        .unwrap();
    let delete_operation = lock(&store.state)
        .tombstones
        .get(&(
            CloudItemId::new("root").unwrap(),
            "renamed-remote-dir".to_owned(),
        ))
        .unwrap()
        .mutation_intent()
        .operation_id()
        .clone();
    assert_eq!(
        MutationRunner
            .resume(&delete_operation, generation, &*store, &backend)
            .await
            .unwrap(),
        MutationRunOutcome::Completed
    );
    assert!(!lock(&backend.state).items.contains_key(created.key()));
    drop(backend);
    let restarted_backend = MemoryRemoteMutationBackend::new(store, Some(&directory)).unwrap();
    assert!(
        !lock(&restarted_backend.state)
            .items
            .contains_key(created.key())
    );
    fs::remove_dir_all(directory).unwrap();
}

#[tokio::test]
async fn fenced_or_failed_namespace_transactions_publish_no_overlay() {
    let (_directory_guard, directory) = test_directory("failure");
    fs::create_dir_all(&directory).unwrap();
    let generation = SessionGeneration::new(2).unwrap();
    let (engine, store, scope) = activate(Some(&directory), generation).await;
    let stale = LinuxCreateDirectoryRequest::new(
        key(&scope, "root").unwrap(),
        "stale",
        0o755,
        0,
        SessionGeneration::new(1).unwrap(),
    )
    .unwrap();
    assert_eq!(
        store.create_directory(&stale).await.unwrap_err().kind(),
        LinuxNamespaceMutationStoreErrorKind::Fenced
    );
    fs::remove_file(directory.join("writeback.json")).unwrap();
    fs::remove_dir(&directory).unwrap();
    fs::write(&directory, b"not-a-directory").unwrap();
    let error = engine
        .create_directory(LINUX_ROOT_INODE, "failed", 0o755, 0)
        .await
        .unwrap_err();
    assert_eq!(
        error.error_code(),
        aster_forge_cloud_files_linux::LinuxErrorCode::Io
    );
    assert_eq!(
        engine
            .lookup(LINUX_ROOT_INODE, "failed")
            .await
            .unwrap_err()
            .error_code(),
        aster_forge_cloud_files_linux::LinuxErrorCode::NotFound
    );
    assert!(lock(&store.state).namespace_items.is_empty());
    fs::remove_file(directory).unwrap();
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "the remote overlay scenario checks each namespace transition and its exact ordered invalidation plan"
)]
async fn durable_remote_overlay_updates_namespace_and_emits_exact_invalidations() {
    let (engine, _, scope) = activate(None, SessionGeneration::new(1).unwrap()).await;
    let before = engine.open_directory(LINUX_ROOT_INODE).await.unwrap();
    let remote_key = key(&scope, "remote-new").unwrap();
    let remote_record = LinuxInodeRecord::new(
        remote_key.clone(),
        LinuxInode::new(100).unwrap(),
        LinuxInodeGeneration::new(7).unwrap(),
    );
    let remote_item = CloudItem::directory(
        remote_key.clone(),
        Some(CloudItemId::new("root").unwrap()),
        "remote-new",
        metadata_revision("remote-new-m1").unwrap(),
    )
    .unwrap();
    let create_plan = engine
        .apply_remote_change(LinuxRemoteChange::Upsert(
            aster_forge_cloud_files_linux::LinuxRemoteUpsert::new(
                LinuxRemoteEntry::new(remote_item, remote_record.clone()),
                None,
                None,
            ),
        ))
        .await
        .unwrap();
    assert_eq!(
        create_plan,
        vec![
            LinuxInvalidation::Entry {
                parent: LINUX_ROOT_INODE,
                name: "remote-new".to_owned(),
            },
            LinuxInvalidation::Inode {
                inode: remote_record.inode(),
            },
        ]
    );
    assert_eq!(
        engine
            .lookup(LINUX_ROOT_INODE, "remote-new")
            .await
            .unwrap()
            .attributes()
            .inode(),
        remote_record.inode()
    );
    assert!(
        !snapshot_names(&engine, LINUX_ROOT_INODE, before)
            .iter()
            .any(|name| name == "remote-new")
    );

    let docs = engine.lookup(LINUX_ROOT_INODE, "docs").await.unwrap();
    let moved_item = CloudItem::directory(
        remote_key.clone(),
        Some(docs.key().item_id().clone()),
        "moved-remote",
        metadata_revision("remote-new-m2").unwrap(),
    )
    .unwrap();
    let move_plan = engine
        .apply_remote_change(LinuxRemoteChange::Upsert(
            aster_forge_cloud_files_linux::LinuxRemoteUpsert::new(
                LinuxRemoteEntry::new(moved_item, remote_record.clone()),
                Some(
                    aster_forge_cloud_files_linux::LinuxRemoteLocation::new(
                        key(&scope, "root").unwrap(),
                        "remote-new",
                    )
                    .unwrap(),
                ),
                None,
            ),
        ))
        .await
        .unwrap();
    assert_eq!(
        move_plan,
        vec![
            LinuxInvalidation::Entry {
                parent: LINUX_ROOT_INODE,
                name: "remote-new".to_owned(),
            },
            LinuxInvalidation::Entry {
                parent: docs.attributes().inode(),
                name: "moved-remote".to_owned(),
            },
            LinuxInvalidation::Inode {
                inode: remote_record.inode(),
            },
        ]
    );
    assert_eq!(
        engine
            .lookup(LINUX_ROOT_INODE, "remote-new")
            .await
            .unwrap_err()
            .error_code(),
        aster_forge_cloud_files_linux::LinuxErrorCode::NotFound
    );
    assert_eq!(
        engine
            .lookup(docs.attributes().inode(), "moved-remote")
            .await
            .unwrap()
            .attributes()
            .inode(),
        remote_record.inode()
    );

    let invalid_record = LinuxInodeRecord::new(
        remote_key.clone(),
        LinuxInode::new(3).unwrap(),
        LinuxInodeGeneration::new(7).unwrap(),
    );
    let invalid_item = CloudItem::directory(
        remote_key.clone(),
        Some(docs.key().item_id().clone()),
        "invalid",
        metadata_revision("invalid-m").unwrap(),
    )
    .unwrap();
    assert!(
        engine
            .apply_remote_change(LinuxRemoteChange::Upsert(
                aster_forge_cloud_files_linux::LinuxRemoteUpsert::new(
                    LinuxRemoteEntry::new(invalid_item, invalid_record),
                    None,
                    None,
                ),
            ))
            .await
            .is_err()
    );
    assert_eq!(
        engine
            .lookup(docs.attributes().inode(), "moved-remote")
            .await
            .unwrap()
            .attributes()
            .inode(),
        remote_record.inode()
    );

    let delete = LinuxRemoteDelete::new(
        remote_key,
        remote_record.clone(),
        docs.key().clone(),
        "moved-remote",
        LinuxNodeKind::Directory,
    )
    .unwrap();
    assert_eq!(
        engine
            .apply_remote_change(LinuxRemoteChange::Delete(delete))
            .await
            .unwrap(),
        vec![LinuxInvalidation::Delete {
            parent: docs.attributes().inode(),
            child: remote_record.inode(),
            name: "moved-remote".to_owned(),
        }]
    );
    assert_eq!(
        engine
            .lookup(docs.attributes().inode(), "moved-remote")
            .await
            .unwrap_err()
            .error_code(),
        aster_forge_cloud_files_linux::LinuxErrorCode::NotFound
    );
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "the atomicity scenario exercises stale locations and replacement proofs without splitting shared preconditions"
)]
async fn remote_overlay_rejects_stale_previous_and_unproven_replacements_atomically() {
    let (engine, _, scope) = activate(None, SessionGeneration::new(1).unwrap()).await;
    let remote_key = key(&scope, "remote-validation").unwrap();
    let remote_record = LinuxInodeRecord::new(
        remote_key.clone(),
        LinuxInode::new(110).unwrap(),
        LinuxInodeGeneration::new(1).unwrap(),
    );
    let initial = CloudItem::directory(
        remote_key.clone(),
        Some(CloudItemId::new("root").unwrap()),
        "remote-validation",
        metadata_revision("remote-validation-m1").unwrap(),
    )
    .unwrap();
    engine
        .apply_remote_change(LinuxRemoteChange::Upsert(
            aster_forge_cloud_files_linux::LinuxRemoteUpsert::new(
                LinuxRemoteEntry::new(initial, remote_record.clone()),
                None,
                None,
            ),
        ))
        .await
        .unwrap();

    let docs = engine.lookup(LINUX_ROOT_INODE, "docs").await.unwrap();
    let moved = CloudItem::directory(
        remote_key.clone(),
        Some(docs.key().item_id().clone()),
        "remote-moved",
        metadata_revision("remote-validation-m2").unwrap(),
    )
    .unwrap();
    assert!(
        engine
            .apply_remote_change(LinuxRemoteChange::Upsert(
                aster_forge_cloud_files_linux::LinuxRemoteUpsert::new(
                    LinuxRemoteEntry::new(moved, remote_record.clone()),
                    Some(
                        aster_forge_cloud_files_linux::LinuxRemoteLocation::new(
                            key(&scope, "root").unwrap(),
                            "wrong-current-name",
                        )
                        .unwrap(),
                    ),
                    None,
                ),
            ))
            .await
            .is_err()
    );
    assert_eq!(
        engine
            .lookup(LINUX_ROOT_INODE, "remote-validation")
            .await
            .unwrap()
            .attributes()
            .inode(),
        remote_record.inode()
    );

    let colliding_key = key(&scope, "remote-collision").unwrap();
    let colliding_record = LinuxInodeRecord::new(
        colliding_key.clone(),
        LinuxInode::new(111).unwrap(),
        LinuxInodeGeneration::new(1).unwrap(),
    );
    let colliding = CloudItem::directory(
        colliding_key,
        Some(CloudItemId::new("root").unwrap()),
        "docs",
        metadata_revision("remote-collision-m1").unwrap(),
    )
    .unwrap();
    assert!(
        engine
            .apply_remote_change(LinuxRemoteChange::Upsert(
                aster_forge_cloud_files_linux::LinuxRemoteUpsert::new(
                    LinuxRemoteEntry::new(colliding.clone(), colliding_record.clone()),
                    None,
                    None,
                ),
            ))
            .await
            .is_err()
    );

    let wrong_kind_replacement = LinuxRemoteDelete::new(
        docs.key().clone(),
        LinuxInodeRecord::new(
            docs.key().clone(),
            docs.attributes().inode(),
            docs.generation(),
        ),
        key(&scope, "root").unwrap(),
        "docs",
        LinuxNodeKind::File,
    )
    .unwrap();
    assert!(
        engine
            .apply_remote_change(LinuxRemoteChange::Upsert(
                aster_forge_cloud_files_linux::LinuxRemoteUpsert::new(
                    LinuxRemoteEntry::new(colliding, colliding_record),
                    None,
                    Some(wrong_kind_replacement),
                ),
            ))
            .await
            .is_err()
    );
    assert_eq!(
        engine.lookup(LINUX_ROOT_INODE, "docs").await.unwrap().key(),
        docs.key()
    );
}
