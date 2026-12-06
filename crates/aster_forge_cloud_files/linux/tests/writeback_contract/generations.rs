//! Generation fencing, restarts and recovery of writeback sessions.

use super::*;

#[tokio::test]
async fn late_older_generation_is_fenced_after_a_newer_concurrent_commit() {
    let (engine, store, inode) = fixture_engine().await;
    let handle = engine
        .open_file(inode, LinuxFileAccess::ReadWrite)
        .await
        .expect("write handle should open");
    store.configure(|state| state.defer_first_commit = true);

    let ready = store.first_commit_ready.notified();
    let first_engine = engine.clone();
    let first = tokio::spawn(async move {
        first_engine
            .write_file(inode, handle, 0, Bytes::from_static(b"x"))
            .await
    });
    ready.await;

    assert_eq!(
        engine
            .write_file(inode, handle, 1, Bytes::from_static(b"y"))
            .await
            .expect("newer generation should apply first"),
        1
    );
    store.release_first_commit.notify_one();
    assert!(matches!(
        first.await.expect("first write task should join"),
        Err(LinuxCloudFilesError::InvalidBackendResponse { .. })
    ));
    assert_eq!(
        engine
            .read_file(inode, handle, 0, 2)
            .await
            .expect("durably staged bytes should remain readable"),
        Bytes::from_static(b"xy")
    );
}

#[tokio::test]
async fn restart_restores_dirty_size_and_reopens_without_remote_content_hydration() {
    let store = Arc::new(MemoryWritebackStore::default());
    let first_backend = FixtureBackend::new();
    let first_probe = first_backend.clone();
    let (first_readonly, inode) = fixture_readonly(first_backend);
    let first = LinuxWritableEngine::activate(
        first_readonly,
        store.clone(),
        SessionGeneration::new(1).expect("generation should be valid"),
    )
    .await
    .expect("first mount should activate");
    let first_handle = first
        .open_file(inode, LinuxFileAccess::ReadWrite)
        .await
        .expect("base file should hydrate");
    assert_eq!(first_probe.content_reads(), 1);
    first
        .write_file(inode, first_handle, 6, Bytes::from_static(b"XYZ"))
        .await
        .expect("dirty generation should persist");
    first
        .release_file(first_handle)
        .await
        .expect("first handle should release");

    let second_backend = FixtureBackend::new();
    let second_probe = second_backend.clone();
    let (second_readonly, second_inode) = fixture_readonly(second_backend);
    let second = LinuxWritableEngine::activate(
        second_readonly,
        store,
        SessionGeneration::new(2).expect("generation should be valid"),
    )
    .await
    .expect("restart mount should recover");
    assert_eq!(inode, second_inode);
    assert_eq!(
        second
            .getattr(inode, None)
            .await
            .expect("dirty attributes should recover")
            .attributes()
            .size(),
        9
    );
    assert_eq!(second_probe.content_reads(), 0);
    let recovered_handle = second
        .open_file(inode, LinuxFileAccess::ReadWrite)
        .await
        .expect("dirty staging should reopen");
    assert_eq!(second_probe.content_reads(), 0);
    assert_eq!(
        second
            .read_file(inode, recovered_handle, 0, 9)
            .await
            .expect("recovered bytes should read"),
        Bytes::from_static(b"abcdefXYZ")
    );
    assert_eq!(
        second
            .write_file(inode, recovered_handle, 0, Bytes::from_static(b"R"))
            .await
            .expect("recovered generation should advance"),
        1
    );
}

#[tokio::test]
async fn newer_mount_generation_fences_old_writeback_sessions() {
    let store = Arc::new(MemoryWritebackStore::default());
    let (first_readonly, inode) = fixture_readonly(FixtureBackend::new());
    let first = LinuxWritableEngine::activate(
        first_readonly,
        store.clone(),
        SessionGeneration::new(1).expect("generation should be valid"),
    )
    .await
    .expect("first mount should activate");
    let stale_handle = first
        .open_file(inode, LinuxFileAccess::ReadWrite)
        .await
        .expect("first handle should open");
    first
        .write_file(inode, stale_handle, 0, Bytes::from_static(b"x"))
        .await
        .expect("first dirty generation should persist");

    let (second_readonly, _) = fixture_readonly(FixtureBackend::new());
    let second = LinuxWritableEngine::activate(
        second_readonly,
        store,
        SessionGeneration::new(2).expect("generation should be valid"),
    )
    .await
    .expect("second mount should activate");
    let current_handle = second
        .open_file(inode, LinuxFileAccess::ReadWrite)
        .await
        .expect("recovered handle should open");
    second
        .write_file(inode, current_handle, 1, Bytes::from_static(b"y"))
        .await
        .expect("new mount should advance dirty state");

    assert!(matches!(
        first
            .write_file(inode, stale_handle, 2, Bytes::from_static(b"z"))
            .await,
        Err(LinuxCloudFilesError::WritebackStore(error))
            if error.kind()
                == aster_forge_cloud_files_core::CloudFilesStoreErrorKind::Conflict
    ));
    assert_eq!(
        second
            .read_file(inode, current_handle, 0, 6)
            .await
            .expect("current staging should remain intact"),
        Bytes::from_static(b"xycdef")
    );
}

#[tokio::test]
async fn recovery_rejects_wrong_scope_unknown_root_and_conflicting_snapshots() {
    let backend = FixtureBackend::new();
    let wrong_scope = CloudScope::new(
        CloudNamespaceId::new("other").expect("namespace should be valid"),
        CloudRootId::new("root").expect("root should be valid"),
    );
    let cases = [
        vec![local_snapshot(
            CloudItemKey::new(
                wrong_scope,
                CloudItemId::new("file").expect("item should be valid"),
            ),
            1,
            6,
        )],
        vec![local_snapshot(
            CloudItemKey::new(
                backend.scope.clone(),
                CloudItemId::new("missing").expect("item should be valid"),
            ),
            1,
            6,
        )],
        vec![local_snapshot(backend.root.key().clone(), 1, 0)],
        vec![
            local_snapshot(backend.file.key().clone(), 1, 6),
            local_snapshot(backend.file.key().clone(), 2, 7),
        ],
    ];

    for snapshots in cases {
        let store = Arc::new(MemoryWritebackStore::default());
        store.configure(|state| state.recovery_override = Some(snapshots));
        let (readonly, _) = fixture_readonly(backend.clone());
        assert!(matches!(
            LinuxWritableEngine::activate(
                readonly,
                store,
                SessionGeneration::new(1).expect("generation should be valid"),
            )
            .await,
            Err(LinuxCloudFilesError::ScopeMismatch
                | LinuxCloudFilesError::InvalidBackendResponse { .. })
        ));
    }
}

#[tokio::test]
async fn recovered_open_rejects_a_session_from_another_mount_generation() {
    let store = Arc::new(MemoryWritebackStore::default());
    let (first_readonly, inode) = fixture_readonly(FixtureBackend::new());
    let first = LinuxWritableEngine::activate(
        first_readonly,
        store.clone(),
        SessionGeneration::new(1).expect("generation should be valid"),
    )
    .await
    .expect("first mount should activate");
    let handle = first
        .open_file(inode, LinuxFileAccess::Write)
        .await
        .expect("first handle should open");
    first
        .write_file(inode, handle, 0, Bytes::from_static(b"x"))
        .await
        .expect("dirty generation should persist");
    first
        .release_file(handle)
        .await
        .expect("first handle should release");
    store.configure(|state| state.wrong_recovered_session_generation = true);

    let (second_readonly, _) = fixture_readonly(FixtureBackend::new());
    let second = LinuxWritableEngine::activate(
        second_readonly,
        store,
        SessionGeneration::new(2).expect("generation should be valid"),
    )
    .await
    .expect("second mount should activate");
    assert!(matches!(
        second.open_file(inode, LinuxFileAccess::Read).await,
        Err(LinuxCloudFilesError::InvalidBackendResponse { .. })
    ));
}
