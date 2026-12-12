//! Writeback reads, writes, access modes and write boundaries.

use super::*;

#[tokio::test]
async fn writeback_hydrates_reads_writes_extends_truncates_syncs_and_releases() {
    let (engine, store, inode) = fixture_engine().await;
    let handle = engine
        .open_file(inode, LinuxFileAccess::ReadWrite)
        .await
        .expect("writable file should open");
    assert_eq!(
        engine
            .read_file(inode, handle, 0, 6)
            .await
            .expect("base bytes should read"),
        Bytes::from_static(b"abcdef")
    );
    assert_eq!(
        engine
            .write_file(inode, handle, 2, Bytes::from_static(b"XY"))
            .await
            .expect("positioned write should persist"),
        2
    );
    assert_eq!(
        engine
            .read_file(inode, handle, 0, 6)
            .await
            .expect("staged bytes should be visible"),
        Bytes::from_static(b"abXYef")
    );
    engine
        .write_file(inode, handle, 8, Bytes::from_static(b"z"))
        .await
        .expect("sparse extension should persist");
    assert_eq!(
        engine
            .read_file(inode, handle, 6, 3)
            .await
            .expect("extended bytes should read"),
        Bytes::from_static(&[0, 0, b'z'])
    );
    assert_eq!(
        engine
            .getattr(inode, Some(handle))
            .await
            .expect("staged attributes should load")
            .attributes()
            .size(),
        9
    );
    let node = engine
        .truncate_file(inode, handle, 4)
        .await
        .expect("truncate should persist");
    assert_eq!(node.attributes().size(), 4);
    assert_eq!(
        engine
            .read_file(inode, handle, 0, 8)
            .await
            .expect("truncated bytes should read"),
        Bytes::from_static(b"abXY")
    );
    engine
        .sync_file(inode, handle, LinuxSyncScope::DataAndMetadata)
        .await
        .expect("flush-style sync should be idempotent");
    engine
        .sync_file(inode, handle, LinuxSyncScope::DataOnly)
        .await
        .expect("data-only fsync should be idempotent");
    engine
        .release_file(handle)
        .await
        .expect("release should close staging");
    assert_eq!(lock(&store.state).closed.len(), 1);
    assert!(matches!(
        engine.read_file(inode, handle, 0, 1).await,
        Err(LinuxCloudFilesError::StaleHandle)
    ));
}

#[tokio::test]
async fn access_modes_and_handle_identity_are_enforced() {
    let (engine, _, inode) = fixture_engine().await;
    let read = engine
        .open_file(inode, LinuxFileAccess::Read)
        .await
        .expect("read handle should open");
    assert!(matches!(
        engine
            .write_file(inode, read, 0, Bytes::from_static(b"x"))
            .await,
        Err(LinuxCloudFilesError::AccessModeMismatch)
    ));
    assert_eq!(
        engine
            .read_file(inode, read, 1, 2)
            .await
            .expect("remote read should work"),
        Bytes::from_static(b"bc")
    );
    engine
        .sync_file(inode, read, LinuxSyncScope::DataAndMetadata)
        .await
        .expect("read-only flush should be an idempotent no-op");
    engine
        .sync_file(inode, read, LinuxSyncScope::DataOnly)
        .await
        .expect("read-only fsync should be an idempotent no-op");
    engine
        .release_file(read)
        .await
        .expect("remote handle should release");

    let write = engine
        .open_file(inode, LinuxFileAccess::Write)
        .await
        .expect("write handle should open");
    assert!(matches!(
        engine.read_file(inode, write, 0, 1).await,
        Err(LinuxCloudFilesError::AccessModeMismatch)
    ));
    assert!(matches!(
        engine
            .write_file(
                LinuxInode::new(3).expect("inode should be valid"),
                write,
                0,
                Bytes::from_static(b"x")
            )
            .await,
        Err(LinuxCloudFilesError::AccessModeMismatch | LinuxCloudFilesError::StaleHandle)
    ));
    engine
        .release_file(write)
        .await
        .expect("write handle should release");
}

#[tokio::test]
async fn writeback_rejects_store_identity_partial_read_and_generation_regression() {
    let (engine, store, inode) = fixture_engine().await;
    store.configure(|state| state.wrong_open_key = true);
    assert!(matches!(
        engine.open_file(inode, LinuxFileAccess::Write).await,
        Err(LinuxCloudFilesError::InvalidBackendResponse { .. })
    ));

    let (engine, store, inode) = fixture_engine().await;
    let handle = engine
        .open_file(inode, LinuxFileAccess::ReadWrite)
        .await
        .expect("write handle should open");
    store.configure(|state| state.partial_reads = true);
    assert!(matches!(
        engine.read_file(inode, handle, 0, 2).await,
        Err(LinuxCloudFilesError::InvalidBackendResponse { .. })
    ));
    store.configure(|state| {
        state.partial_reads = false;
        state.wrong_commit_key = true;
    });
    assert!(matches!(
        engine
            .write_file(inode, handle, 0, Bytes::from_static(b"x"))
            .await,
        Err(LinuxCloudFilesError::InvalidBackendResponse { .. })
    ));

    let (engine, store, inode) = fixture_engine().await;
    let handle = engine
        .open_file(inode, LinuxFileAccess::Write)
        .await
        .expect("write handle should open");
    engine
        .write_file(inode, handle, 0, Bytes::from_static(b"x"))
        .await
        .expect("first generation should commit");
    store.configure(|state| state.regress_generation = true);
    assert!(matches!(
        engine
            .write_file(inode, handle, 1, Bytes::from_static(b"y"))
            .await,
        Err(LinuxCloudFilesError::InvalidBackendResponse { .. })
    ));

    let (engine, store, inode) = fixture_engine().await;
    let handle = engine
        .open_file(inode, LinuxFileAccess::Write)
        .await
        .expect("write handle should open");
    engine
        .write_file(inode, handle, 0, Bytes::from_static(b"x"))
        .await
        .expect("first generation should commit");
    store.configure(|state| state.conflicting_sync_snapshot = true);
    assert!(matches!(
        engine
            .sync_file(inode, handle, LinuxSyncScope::DataAndMetadata)
            .await,
        Err(LinuxCloudFilesError::InvalidBackendResponse { .. })
    ));
}

#[tokio::test]
async fn empty_and_overflowing_writes_have_deterministic_boundaries() {
    let (engine, _, inode) = fixture_engine().await;
    let handle = engine
        .open_file(inode, LinuxFileAccess::Write)
        .await
        .expect("write handle should open");
    assert_eq!(
        engine
            .write_file(inode, handle, u64::MAX, Bytes::new())
            .await
            .expect("empty writes should be no-ops"),
        0
    );
    assert!(matches!(
        engine
            .write_file(inode, handle, u64::MAX, Bytes::from_static(b"x"))
            .await,
        Err(LinuxCloudFilesError::InvalidConfiguration { .. })
    ));
}

#[tokio::test]
async fn write_hydration_rejects_content_of_another_revision_with_the_core_error() {
    let (engine, store, inode) =
        fixture_engine_with(FixtureBackend::new().with_wrong_content_revision()).await;
    assert!(matches!(
        engine.open_file(inode, LinuxFileAccess::ReadWrite).await,
        Err(LinuxCloudFilesError::Core(
            CloudFilesCoreError::InvalidContentResponse {
                reason: "response revision does not match the requested revision"
            }
        ))
    ));
    assert_eq!(
        lock(&store.state).next_session,
        0,
        "no write session should open from rejected content"
    );
}
