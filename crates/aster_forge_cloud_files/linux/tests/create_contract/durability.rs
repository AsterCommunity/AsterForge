//! Durable acceptance, restarts and mount-generation fencing of creates.

use super::*;

#[tokio::test]
async fn invalid_product_acceptance_is_rejected_for_every_identity_boundary() {
    for fault in [
        AcceptanceFault::WrongItemKey,
        AcceptanceFault::WrongParent,
        AcceptanceFault::WrongSessionGeneration,
        AcceptanceFault::DuplicateInode,
        AcceptanceFault::FutureIntentGeneration,
    ] {
        let backend = FixtureBackend::new();
        let store = Arc::new(MemoryCreateStore::new(backend.root.key()));
        let engine = activate(backend, store.clone(), 1).await;
        store.configure(|state| state.fault = Some(fault));
        assert!(matches!(
            engine
                .create_file(
                    LINUX_ROOT_INODE,
                    "invalid.txt",
                    0o100_644,
                    0,
                    LinuxFileAccess::Write,
                )
                .await,
            Err(LinuxCloudFilesError::InvalidBackendResponse { .. })
        ));
        assert!(
            engine
                .lookup(LINUX_ROOT_INODE, "invalid.txt")
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn an_invalid_durable_intent_from_the_namespace_store_is_the_core_error() {
    let backend = FixtureBackend::new();
    let store = Arc::new(MemoryCreateStore::new(backend.root.key()));
    let engine = activate(backend, store.clone(), 1).await;
    store.configure(|state| state.fault = Some(AcceptanceFault::IntentWithLocalContent));
    assert!(matches!(
        engine
            .create_file(
                LINUX_ROOT_INODE,
                "invalid-intent.txt",
                0o100_644,
                0,
                LinuxFileAccess::Write,
            )
            .await,
        Err(LinuxCloudFilesError::Core(
            CloudFilesCoreError::InvalidMutationIntent {
                reason: "local content snapshot is only valid for content mutation"
            }
        ))
    ));
    assert!(
        engine
            .lookup(LINUX_ROOT_INODE, "invalid-intent.txt")
            .await
            .is_err()
    );
}

#[tokio::test]
async fn durable_acceptance_survives_lost_reply_and_restart_without_remote_hydration() {
    let backend = FixtureBackend::new();
    let store = Arc::new(MemoryCreateStore::new(backend.root.key()));
    let first = activate(backend.clone(), store.clone(), 1).await;
    let request = LinuxCreateFileRequest::new(
        backend.root.key().clone(),
        "lost-reply.txt",
        0o100_644,
        0,
        LinuxFileAccess::ReadWrite,
        first.session_generation(),
    )
    .expect("request should be valid");
    let accepted = store
        .create_file(&request)
        .await
        .expect("product transaction should commit");
    let expected_key = accepted.created().item().key().clone();
    let expected_inode = accepted.created().inode_record().inode();
    drop(first);

    let second = activate(backend.clone(), store, 2).await;
    let recovered = second
        .lookup(LINUX_ROOT_INODE, "lost-reply.txt")
        .await
        .expect("restart should recover the durable create");
    assert_eq!(recovered.key(), &expected_key);
    assert_eq!(recovered.attributes().inode(), expected_inode);
    let handle = second
        .open_file(expected_inode, LinuxFileAccess::ReadWrite)
        .await
        .expect("recovered empty staging should open");
    assert!(
        second
            .read_file(expected_inode, handle, 0, 1)
            .await
            .expect("recovered empty staging should read")
            .is_empty()
    );
    assert_eq!(backend.content_reads.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn created_dirty_bytes_and_size_survive_a_new_mount_generation() {
    let backend = FixtureBackend::new();
    let store = Arc::new(MemoryCreateStore::new(backend.root.key()));
    let first = activate(backend.clone(), store.clone(), 1).await;
    let (node, handle) = first
        .create_file(
            LINUX_ROOT_INODE,
            "restart-dirty.txt",
            0o100_644,
            0,
            LinuxFileAccess::ReadWrite,
        )
        .await
        .expect("create should succeed");
    first
        .write_file(
            node.attributes().inode(),
            handle,
            0,
            Bytes::from_static(b"durable create bytes"),
        )
        .await
        .expect("created bytes should persist");
    first
        .release_file(handle)
        .await
        .expect("first handle should release");
    drop(first);

    let second = activate(backend.clone(), store, 2).await;
    let recovered = second
        .lookup(LINUX_ROOT_INODE, "restart-dirty.txt")
        .await
        .expect("created namespace record should recover");
    assert_eq!(recovered.key(), node.key());
    assert_eq!(recovered.attributes().inode(), node.attributes().inode());
    assert_eq!(recovered.generation(), node.generation());
    assert_eq!(recovered.attributes().size(), 20);
    let reopened = second
        .open_file(recovered.attributes().inode(), LinuxFileAccess::Read)
        .await
        .expect("dirty created file should reopen");
    assert_eq!(
        second
            .read_file(recovered.attributes().inode(), reopened, 0, 64)
            .await
            .expect("dirty created bytes should read"),
        Bytes::from_static(b"durable create bytes")
    );
    assert_eq!(backend.content_reads.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn newer_mount_generation_fences_late_create_and_preserves_recovery() {
    let backend = FixtureBackend::new();
    let store = Arc::new(MemoryCreateStore::new(backend.root.key()));
    let first = activate(backend.clone(), store.clone(), 1).await;
    let second = activate(backend, store, 2).await;
    assert!(matches!(
        first
            .create_file(
                LINUX_ROOT_INODE,
                "stale.txt",
                0o100_644,
                0,
                LinuxFileAccess::Write,
            )
            .await,
        Err(LinuxCloudFilesError::NamespaceStore(error))
            if error.kind() == LinuxNamespaceMutationStoreErrorKind::Fenced
    ));
    second
        .create_file(
            LINUX_ROOT_INODE,
            "current.txt",
            0o100_644,
            0,
            LinuxFileAccess::Write,
        )
        .await
        .expect("current mount should create");
}

#[test]
fn namespace_request_and_error_values_preserve_exact_boundaries() {
    let backend = FixtureBackend::new();
    let request = LinuxCreateFileRequest::new(
        backend.root.key().clone(),
        "exact.txt",
        u32::MAX,
        0o077,
        LinuxFileAccess::ReadWrite,
        SessionGeneration::new(u64::MAX).expect("generation should be valid"),
    )
    .expect("request should be valid");
    assert_eq!(request.parent_key(), backend.root.key());
    assert_eq!(request.name(), "exact.txt");
    assert_eq!(request.mode(), u32::MAX);
    assert_eq!(request.umask(), 0o077);
    assert_eq!(request.access(), LinuxFileAccess::ReadWrite);
    assert_eq!(request.session_generation().get(), u64::MAX);

    for kind in [
        LinuxNamespaceMutationStoreErrorKind::NotFound,
        LinuxNamespaceMutationStoreErrorKind::AlreadyExists,
        LinuxNamespaceMutationStoreErrorKind::Fenced,
        LinuxNamespaceMutationStoreErrorKind::Conflict,
        LinuxNamespaceMutationStoreErrorKind::PersistenceFailure,
    ] {
        let error = LinuxNamespaceMutationStoreError::new(kind, "exact context");
        assert_eq!(error.kind(), kind);
        assert_eq!(error.context(), "exact context");
    }
}
