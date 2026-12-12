//! Creating files: handles, staging, conflicts, invalid input and store failures.
#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use super::*;

#[tokio::test]
async fn create_returns_stable_entry_open_handle_and_durable_empty_staging() {
    let backend = FixtureBackend::new();
    let store = Arc::new(MemoryCreateStore::new(backend.root.key()));
    let engine = activate(backend.clone(), store.clone(), 1).await;
    let (node, handle) = engine
        .create_file(
            LINUX_ROOT_INODE,
            "new.txt",
            0o100_664,
            0o002,
            LinuxFileAccess::ReadWrite,
        )
        .await
        .expect("create should succeed");
    assert_eq!(node.key().item_id().as_str(), "created-1");
    assert_eq!(node.attributes().inode().get(), 101);
    assert_eq!(node.generation().get(), 1);
    assert_eq!(node.attributes().size(), 0);
    assert!(
        engine
            .read_file(node.attributes().inode(), handle, 0, 8)
            .await
            .expect("empty staging should read")
            .is_empty()
    );
    assert_eq!(backend.content_reads.load(Ordering::SeqCst), 0);
    let state = lock(&store.state);
    let created = state
        .created
        .get(node.key())
        .expect("create record should be durable");
    assert!(matches!(
        created.mutation_intent().desired(),
        DesiredMutation::Create { name, .. } if name == "new.txt"
    ));
    assert_eq!(created.inode_record().inode(), node.attributes().inode());
}

#[tokio::test]
async fn create_write_read_sync_release_reopen_and_directory_snapshot_work() {
    let backend = FixtureBackend::new();
    let store = Arc::new(MemoryCreateStore::new(backend.root.key()));
    let engine = activate(backend, store, 1).await;
    let before = engine
        .open_directory(LINUX_ROOT_INODE)
        .await
        .expect("directory should open");
    let (node, handle) = engine
        .create_file(
            LINUX_ROOT_INODE,
            "written.txt",
            0o100_644,
            0,
            LinuxFileAccess::ReadWrite,
        )
        .await
        .expect("create should succeed");
    assert!(
        engine
            .directory_snapshot(LINUX_ROOT_INODE, before)
            .expect("old snapshot should remain valid")
            .entries()
            .iter()
            .all(|entry| entry.name() != "written.txt")
    );
    engine
        .write_file(
            node.attributes().inode(),
            handle,
            0,
            Bytes::from_static(b"new file\n"),
        )
        .await
        .expect("write should persist");
    engine
        .sync_file(
            node.attributes().inode(),
            handle,
            LinuxSyncScope::DataAndMetadata,
        )
        .await
        .expect("sync should succeed");
    engine
        .release_file(handle)
        .await
        .expect("create handle should release");
    let reopened = engine
        .open_file(node.attributes().inode(), LinuxFileAccess::Read)
        .await
        .expect("created file should reopen");
    assert_eq!(
        engine
            .read_file(node.attributes().inode(), reopened, 0, 64)
            .await
            .expect("reopened bytes should read"),
        Bytes::from_static(b"new file\n")
    );
    let after = engine
        .open_directory(LINUX_ROOT_INODE)
        .await
        .expect("new directory snapshot should open");
    assert!(
        engine
            .directory_snapshot(LINUX_ROOT_INODE, after)
            .expect("new snapshot should remain valid")
            .entries()
            .iter()
            .any(|entry| entry.name() == "written.txt")
    );
    engine
        .release_directory(before)
        .expect("old directory should release");
    engine
        .release_directory(after)
        .expect("new directory should release");
}

#[tokio::test]
async fn existing_and_concurrent_same_name_create_report_one_conflict() {
    let backend = FixtureBackend::new();
    let store = Arc::new(MemoryCreateStore::new(backend.root.key()));
    let engine = activate(backend, store, 1).await;
    assert!(matches!(
        engine
            .create_file(
                LINUX_ROOT_INODE,
                "file.txt",
                0o100_644,
                0,
                LinuxFileAccess::Write,
            )
            .await,
        Err(LinuxCloudFilesError::NamespaceStore(error))
            if error.kind() == LinuxNamespaceMutationStoreErrorKind::AlreadyExists
    ));
    let (left, right) = tokio::join!(
        engine.create_file(
            LINUX_ROOT_INODE,
            "race.txt",
            0o100_644,
            0,
            LinuxFileAccess::Write,
        ),
        engine.create_file(
            LINUX_ROOT_INODE,
            "race.txt",
            0o100_644,
            0,
            LinuxFileAccess::Write,
        )
    );
    assert_eq!(usize::from(left.is_ok()) + usize::from(right.is_ok()), 1);
    let error = if let Err(error) = left {
        error
    } else {
        right.expect_err("the other racing create should fail")
    };
    assert!(matches!(
        error,
        LinuxCloudFilesError::NamespaceStore(error)
            if error.kind() == LinuxNamespaceMutationStoreErrorKind::AlreadyExists
    ));
}

#[tokio::test]
async fn concurrent_different_name_creates_keep_distinct_stable_allocations() {
    let backend = FixtureBackend::new();
    let store = Arc::new(MemoryCreateStore::new(backend.root.key()));
    let engine = activate(backend, store, 1).await;
    let (left, right) = tokio::join!(
        engine.create_file(
            LINUX_ROOT_INODE,
            "left.txt",
            0o100_644,
            0,
            LinuxFileAccess::Write,
        ),
        engine.create_file(
            LINUX_ROOT_INODE,
            "right.txt",
            0o100_644,
            0,
            LinuxFileAccess::Write,
        )
    );
    let left = left.expect("left create should succeed").0;
    let right = right.expect("right create should succeed").0;
    assert_ne!(left.key(), right.key());
    assert_ne!(left.attributes().inode(), right.attributes().inode());
    assert_ne!(left.generation(), right.generation());
}

#[tokio::test]
async fn invalid_name_parent_and_unconfigured_namespace_fail_before_exposure() {
    let backend = FixtureBackend::new();
    let store = Arc::new(MemoryCreateStore::new(backend.root.key()));
    let engine = activate(backend.clone(), store.clone(), 1).await;
    for name in ["", ".", "..", "a/b", "nul\0name"] {
        assert!(matches!(
            engine
                .create_file(LINUX_ROOT_INODE, name, 0o100_644, 0, LinuxFileAccess::Write,)
                .await,
            Err(LinuxCloudFilesError::InvalidName { .. })
        ));
    }
    assert!(matches!(
        engine
            .create_file(
                LinuxInode::new(2).expect("inode should be valid"),
                "child.txt",
                0o100_644,
                0,
                LinuxFileAccess::Write,
            )
            .await,
        Err(LinuxCloudFilesError::NotDirectory)
    ));
    assert!(matches!(
        engine
            .create_file(
                LinuxInode::new(999).expect("inode should be valid"),
                "child.txt",
                0o100_644,
                0,
                LinuxFileAccess::Write,
            )
            .await,
        Err(LinuxCloudFilesError::UnknownInode { inode: 999 })
    ));

    let (readonly, _) = fixture_readonly(backend);
    let plain = LinuxWritableEngine::activate(
        readonly,
        store,
        SessionGeneration::new(2).expect("generation should be valid"),
    )
    .await
    .expect("plain writable engine should activate");
    assert!(matches!(
        plain
            .create_file(
                LINUX_ROOT_INODE,
                "unsupported.txt",
                0o100_644,
                0,
                LinuxFileAccess::Write,
            )
            .await,
        Err(LinuxCloudFilesError::NamespaceMutationNotConfigured)
    ));
}

#[tokio::test]
async fn store_failure_does_not_expose_an_inode_or_directory_entry() {
    let backend = FixtureBackend::new();
    let store = Arc::new(MemoryCreateStore::new(backend.root.key()));
    let engine = activate(backend, store.clone(), 1).await;
    store.configure(|state| state.fail_next_create = true);
    assert!(matches!(
        engine
            .create_file(
                LINUX_ROOT_INODE,
                "failed.txt",
                0o100_644,
                0,
                LinuxFileAccess::Write,
            )
            .await,
        Err(LinuxCloudFilesError::NamespaceStore(error))
            if error.kind() == LinuxNamespaceMutationStoreErrorKind::PersistenceFailure
    ));
    assert!(engine.lookup(LINUX_ROOT_INODE, "failed.txt").await.is_err());
    assert!(lock(&store.state).created.is_empty());
}
