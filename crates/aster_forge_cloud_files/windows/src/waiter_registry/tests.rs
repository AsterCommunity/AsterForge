#![expect(clippy::map_err_ignore, reason = "test code: a panic fails the test")]
use std::sync::Arc;

use aster_forge_cloud_files_core::{
    Alignment, BackendResult, CloudBackendError, CloudBackendErrorKind, CloudContentBackend,
    CloudItemId, CloudItemKey, CloudNamespaceId, CloudRootId, CloudScope, ContentReadRange,
    ContentReadRequest, ContentReadResponse, ContentRevision, HydrationCoordinator, HydrationError,
    HydrationRequest, SessionGeneration,
};
use async_trait::async_trait;
use bytes::Bytes;

use super::*;
use crate::{
    WindowsCallbackRange, WindowsCancelFetchDataFlags, WindowsConnectionKey, WindowsFetchDataFlags,
    WindowsFileIdentity, WindowsRequestKey, WindowsSyncRootIdentity, WindowsTransferKey,
};

struct ImmediateBackend;

#[async_trait]
impl CloudContentBackend for ImmediateBackend {
    async fn read_content(
        &self,
        request: &ContentReadRequest,
    ) -> BackendResult<ContentReadResponse> {
        let ContentReadRange::Range(range) = request.read_range() else {
            return Err(CloudBackendError::new(
                CloudBackendErrorKind::InvalidRequest,
            ));
        };
        ContentReadResponse::new(
            request.revision().clone(),
            range.offset(),
            Bytes::from(vec![
                0x5a;
                usize::try_from(range.length())
                    .expect("test range length should fit usize")
            ]),
            request.expected_size(),
        )
        .map_err(|_| CloudBackendError::new(CloudBackendErrorKind::InvalidResponse))
    }
}

fn generation() -> SessionGeneration {
    SessionGeneration::new(7).expect("generation fixture should be non-zero")
}

fn item_key() -> CloudItemKey {
    CloudItemKey::new(
        CloudScope::new(
            CloudNamespaceId::new("namespace").expect("namespace fixture should be valid"),
            CloudRootId::new("root").expect("root fixture should be valid"),
        ),
        CloudItemId::new("item").expect("item fixture should be valid"),
    )
}

fn fetch_snapshot() -> WindowsFetchDataSnapshot {
    let key = item_key();
    let info = WindowsCallbackInfoSnapshot::new(
        generation(),
        WindowsConnectionKey::new(1),
        WindowsTransferKey::new(2),
        WindowsRequestKey::new(3),
        None,
        None,
        0,
        4,
        WindowsSyncRootIdentity::encode(key.scope())
            .expect("sync-root identity fixture should encode"),
        5,
        4096,
        WindowsFileIdentity::encode(&key).expect("file identity fixture should encode"),
        None,
        0,
        None,
    )
    .expect("callback info fixture should construct");
    WindowsFetchDataSnapshot::new(
        info,
        WindowsFetchDataFlags::default(),
        WindowsCallbackRange::exact(0, 4096).expect("range fixture should construct"),
        None,
        0,
        0,
    )
}

#[tokio::test]
async fn cancellation_records_completion_that_won_before_registry_matching() {
    let snapshot = fetch_snapshot();
    let range = ByteRange::new(0, 4096).expect("range fixture should be valid");
    let revision =
        ContentRevision::from_slice(b"revision").expect("revision fixture should be valid");
    let coordinator = HydrationCoordinator::new(Arc::new(ImmediateBackend));
    let waiter = coordinator
        .request(HydrationRequest::range(
            item_key(),
            revision,
            4096,
            range,
            Alignment::ONE,
            generation(),
        ))
        .expect("waiter fixture should register");
    let registry = WindowsFetchDataWaiterRegistry::new();
    let registration = registry
        .register(
            &snapshot,
            range,
            waiter.cancellation_handle(),
            FetchTerminalGate::default(),
        )
        .expect("registry fixture should register");
    waiter
        .wait()
        .await
        .expect("immediate waiter should complete before cancellation");

    let cancel = WindowsCancelFetchDataSnapshot::new(
        snapshot.info().clone(),
        WindowsCancelFetchDataFlags::IO_ABORTED,
        WindowsCallbackRange::exact(0, 4096).expect("range fixture should construct"),
    );
    let outcome = registry
        .cancel(&cancel)
        .expect("cancellation fixture should validate");
    assert_eq!(outcome.already_completed(), 1);
    assert_eq!(registry.metrics().completion_races(), 1);
    drop(registration);
    assert_eq!(registry.metrics().active_waiters(), 0);
}

#[test]
fn cancellation_publishes_shared_terminal_gate_before_waiter_resumes() {
    let snapshot = fetch_snapshot();
    let range = ByteRange::new(0, 4096).expect("range fixture should be valid");
    let revision =
        ContentRevision::from_slice(b"revision").expect("revision fixture should be valid");
    let coordinator = HydrationCoordinator::new(Arc::new(ImmediateBackend));
    let waiter = coordinator
        .request(HydrationRequest::range(
            item_key(),
            revision,
            4096,
            range,
            Alignment::ONE,
            generation(),
        ))
        .expect("waiter fixture should register");
    let terminal = FetchTerminalGate::default();
    let registry = WindowsFetchDataWaiterRegistry::new();
    let _registration = registry
        .register(
            &snapshot,
            range,
            waiter.cancellation_handle(),
            terminal.clone(),
        )
        .expect("registry fixture should register");
    let cancel = WindowsCancelFetchDataSnapshot::new(
        snapshot.info().clone(),
        WindowsCancelFetchDataFlags::IO_ABORTED,
        WindowsCallbackRange::exact(0, 4096).expect("range fixture should construct"),
    );

    registry
        .cancel(&cancel)
        .expect("cancellation fixture should validate");

    assert!(terminal.platform_cancelled());
    assert!(!terminal.begin_native());
}

#[test]
fn registration_overflow_errors_do_not_insert_partial_state() {
    let snapshot = fetch_snapshot();
    let range = ByteRange::new(0, 4096).expect("range fixture should be valid");
    let revision =
        ContentRevision::from_slice(b"revision").expect("revision fixture should be valid");
    let coordinator = HydrationCoordinator::new(Arc::new(ImmediateBackend));
    let waiter = coordinator
        .request(HydrationRequest::range(
            item_key(),
            revision,
            4096,
            range,
            Alignment::ONE,
            generation(),
        ))
        .expect("waiter fixture should register");
    let cancellation = waiter.cancellation_handle();

    let identity_overflow = WindowsFetchDataWaiterRegistry::new();
    lock(&identity_overflow.state).next_id = u64::MAX;
    assert!(matches!(
        identity_overflow.register(
            &snapshot,
            range,
            cancellation.clone(),
            FetchTerminalGate::default(),
        ),
        Err(WindowsCloudFilesError::ActiveFetchWaiterIdOverflow)
    ));
    assert_eq!(identity_overflow.metrics().active_waiters(), 0);

    let count_overflow = WindowsFetchDataWaiterRegistry::new();
    lock(&count_overflow.state).metrics.active_waiters = usize::MAX;
    assert!(matches!(
        count_overflow.register(&snapshot, range, cancellation, FetchTerminalGate::default(),),
        Err(WindowsCloudFilesError::ActiveFetchWaiterCountOverflow)
    ));
    assert_eq!(lock(&count_overflow.state).next_id, 0);
    assert!(lock(&count_overflow.state).waiters.is_empty());
}

#[tokio::test]
async fn watchdog_poll_cancels_pending_waiter_and_progress_refreshes_deadline() {
    let snapshot = fetch_snapshot();
    let range = ByteRange::new(0, 4096).expect("range fixture should be valid");
    let revision =
        ContentRevision::from_slice(b"revision").expect("revision fixture should be valid");
    let coordinator = HydrationCoordinator::new(Arc::new(ImmediateBackend));
    let waiter = coordinator
        .request(HydrationRequest::range(
            item_key(),
            revision,
            4096,
            range,
            Alignment::ONE,
            generation(),
        ))
        .expect("waiter fixture should register");
    let config = WindowsFetchDataWatchdogConfig::new(std::time::Duration::from_secs(5))
        .expect("watchdog fixture should be valid");
    let registry = WindowsFetchDataWaiterRegistry::with_watchdog_config(config);
    let start = std::time::Instant::now();
    let registration = registry
        .register_at(
            &snapshot,
            range,
            waiter.cancellation_handle(),
            FetchTerminalGate::default(),
            start,
        )
        .expect("registry fixture should register");
    let progress = WindowsFetchDataProgress::new(4096, 1).expect("progress should be valid");
    assert_eq!(
        registry
            .report_progress(
                snapshot.info(),
                progress,
                start + std::time::Duration::from_secs(4)
            )
            .expect("progress should refresh watchdog"),
        1
    );
    assert_eq!(
        registry
            .poll_watchdog(start + std::time::Duration::from_secs(8))
            .cancelled(),
        0
    );
    let outcome = registry.poll_watchdog(start + std::time::Duration::from_secs(9));
    assert_eq!(outcome.cancelled(), 1);
    assert!(registration.watchdog_timed_out());
    assert_eq!(registry.metrics().watchdog_timeouts(), 1);
    assert!(matches!(
        waiter.wait().await,
        Err(HydrationError::Cancelled)
    ));
    drop(registration);
}

#[test]
fn progress_regression_is_rejected_before_waiter_state_changes() {
    let snapshot = fetch_snapshot();
    let range = ByteRange::new(0, 4096).expect("range fixture should be valid");
    let revision =
        ContentRevision::from_slice(b"revision").expect("revision fixture should be valid");
    let coordinator = HydrationCoordinator::new(Arc::new(ImmediateBackend));
    let waiter = coordinator
        .request(HydrationRequest::range(
            item_key(),
            revision,
            4096,
            range,
            Alignment::ONE,
            generation(),
        ))
        .expect("waiter fixture should register");
    let registry = WindowsFetchDataWaiterRegistry::new();
    let start = Instant::now();
    let registration = registry
        .register_at(
            &snapshot,
            range,
            waiter.cancellation_handle(),
            FetchTerminalGate::default(),
            start,
        )
        .expect("registry fixture should register");
    registry
        .report_progress(
            snapshot.info(),
            WindowsFetchDataProgress::new(4096, 2048).expect("progress should be valid"),
            start,
        )
        .expect("first progress should be accepted");
    assert!(matches!(
        registry.report_progress(
            snapshot.info(),
            WindowsFetchDataProgress::new(4096, 1024).expect("sample should be valid"),
            start + std::time::Duration::from_secs(1),
        ),
        Err(WindowsCloudFilesError::InvalidProviderProgress { .. })
    ));
    assert_eq!(registry.metrics().progress_callbacks(), 2);
    assert_eq!(registry.metrics().progress_updates(), 1);
    drop(registration);
}
