//! Windows connection snapshot and session generation contracts.
#![expect(clippy::map_err_ignore, reason = "test code: a panic fails the test")]

use std::{
    ffi::OsString,
    path::PathBuf,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use aster_forge_cloud_files_core::{
    Alignment, BackendResult, ByteRange, CloudBackendError, CloudBackendErrorKind,
    CloudContentBackend, CloudFilesCoreError, CloudItemId, CloudItemKey, CloudNamespaceId,
    CloudRootId, CloudScope, ContentReadRange, ContentReadRequest, ContentReadResponse,
    ContentRevision, HydrationCoordinator, HydrationError, SessionGeneration, SessionState,
};
use aster_forge_cloud_files_windows::{
    CFAPI_MAX_PRIORITY_HINT, CFAPI_TRANSFER_ALIGNMENT_BYTES, WindowsCallbackInfoSnapshot,
    WindowsCallbackRange, WindowsCallbackRangeLength, WindowsCallbackRequest,
    WindowsCancelFetchDataFlags, WindowsCancelFetchDataSnapshot, WindowsCloudFilesError,
    WindowsConnectionKey, WindowsConnectionSession, WindowsFetchDataCancellationOutcome,
    WindowsFetchDataFailure, WindowsFetchDataFlags, WindowsFetchDataPreparation,
    WindowsFetchDataProgress, WindowsFetchDataRequest, WindowsFetchDataSnapshot,
    WindowsFetchDataTransfer, WindowsFetchDataWaiterRegistry, WindowsFetchDataWatchdogConfig,
    WindowsFileIdentity, WindowsObservedNotification, WindowsPreflightSnapshot,
    WindowsProcessInfoSnapshot, WindowsRequestKey, WindowsRestartHydration,
    WindowsSyncRootConnectOptions, WindowsSyncRootIdentity, WindowsTransferKey,
};
use async_trait::async_trait;
use bytes::Bytes;
use tokio::sync::Notify;

fn generation(value: u64) -> SessionGeneration {
    SessionGeneration::new(value).expect("generation fixture should be non-zero")
}

fn scope(namespace: &str, root: &str) -> CloudScope {
    CloudScope::new(
        CloudNamespaceId::new(namespace).expect("namespace fixture should be valid"),
        CloudRootId::new(root).expect("root fixture should be valid"),
    )
}

fn key(namespace: &str, root: &str, item: &str) -> CloudItemKey {
    CloudItemKey::new(
        scope(namespace, root),
        CloudItemId::new(item).expect("item fixture should be valid"),
    )
}

fn info_snapshot() -> WindowsCallbackInfoSnapshot {
    info_snapshot_with_size(i64::MAX as u64)
}

fn info_snapshot_with_size(file_size: u64) -> WindowsCallbackInfoSnapshot {
    WindowsCallbackInfoSnapshot::new(
        generation(7),
        WindowsConnectionKey::new(i64::MIN),
        WindowsTransferKey::new(-42),
        WindowsRequestKey::new(i64::MAX),
        Some(OsString::from(r"\\?\Volume{fixture}")),
        Some(OsString::from("X:")),
        u32::MAX,
        -17,
        WindowsSyncRootIdentity::encode(&scope("namespace", "root"))
            .expect("sync-root identity fixture should encode"),
        i64::MAX,
        file_size,
        WindowsFileIdentity::encode(&key("namespace", "root", "item"))
            .expect("file identity fixture should encode"),
        Some(PathBuf::from(r"\folder\file.txt")),
        CFAPI_MAX_PRIORITY_HINT,
        Some(WindowsProcessInfoSnapshot {
            process_id: u32::MAX,
            image_path: Some(PathBuf::from(r"C:\fixture.exe")),
            package_name: Some(OsString::from("package")),
            application_id: Some(OsString::from("application")),
            command_line: Some(OsString::from("fixture.exe --test")),
            session_id: u32::MAX,
        }),
    )
    .expect("callback info fixture should be valid")
}

fn info_snapshot_with_generation(generation: SessionGeneration) -> WindowsCallbackInfoSnapshot {
    let original = info_snapshot();
    WindowsCallbackInfoSnapshot::new(
        generation,
        original.connection_key(),
        original.transfer_key(),
        original.request_key(),
        original.volume_guid_name().map(OsString::from),
        original.volume_dos_name().map(OsString::from),
        original.volume_serial_number(),
        original.sync_root_file_id(),
        original.sync_root_identity().clone(),
        original.file_id(),
        original.file_size(),
        original.file_identity().clone(),
        original.normalized_path().map(PathBuf::from),
        original.priority_hint(),
        original.process().cloned(),
    )
    .expect("generation fixture should preserve callback info contract")
}

fn fetch_request(file_size: u64, range: WindowsCallbackRange) -> WindowsFetchDataRequest {
    let session = WindowsConnectionSession::new(generation(7));
    let lease = session
        .begin_callback(generation(7))
        .expect("fetch fixture should acquire a callback lease");
    let request = WindowsCallbackRequest::detached_fetch_data(
        WindowsFetchDataSnapshot::new(
            info_snapshot_with_size(file_size),
            WindowsFetchDataFlags::default(),
            range,
            None,
            0,
            0,
        ),
        lease,
    )
    .expect("fetch fixture snapshot and lease should match");
    let WindowsCallbackRequest::FetchData(request) = request else {
        panic!("fetch fixture should construct a fetch request");
    };
    request
}

struct RecordingContentBackend {
    requests: Mutex<Vec<ContentReadRequest>>,
    failure: Option<CloudBackendError>,
}

impl RecordingContentBackend {
    fn successful() -> Self {
        Self {
            requests: Mutex::new(Vec::new()),
            failure: None,
        }
    }

    fn failing(error: CloudBackendError) -> Self {
        Self {
            requests: Mutex::new(Vec::new()),
            failure: Some(error),
        }
    }

    fn requests(&self) -> Vec<ContentReadRequest> {
        match self.requests.lock() {
            Ok(requests) => requests.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }
}

#[async_trait]
impl CloudContentBackend for RecordingContentBackend {
    async fn read_content(
        &self,
        request: &ContentReadRequest,
    ) -> BackendResult<ContentReadResponse> {
        match self.requests.lock() {
            Ok(mut requests) => requests.push(request.clone()),
            Err(poisoned) => poisoned.into_inner().push(request.clone()),
        }
        if let Some(error) = &self.failure {
            return Err(error.clone());
        }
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
                usize::try_from(range.length()).map_err(|_| {
                    CloudBackendError::new(CloudBackendErrorKind::Internal)
                })?
            ]),
            request.expected_size(),
        )
        .map_err(|_| CloudBackendError::new(CloudBackendErrorKind::InvalidResponse))
    }
}

struct BlockingContentBackend {
    requests: Mutex<Vec<ContentReadRequest>>,
    started: Notify,
    release: Notify,
}

impl BlockingContentBackend {
    fn new() -> Self {
        Self {
            requests: Mutex::new(Vec::new()),
            started: Notify::new(),
            release: Notify::new(),
        }
    }

    fn requests(&self) -> Vec<ContentReadRequest> {
        match self.requests.lock() {
            Ok(requests) => requests.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    fn release(&self) {
        self.release.notify_waiters();
    }
}

#[async_trait]
impl CloudContentBackend for BlockingContentBackend {
    async fn read_content(
        &self,
        request: &ContentReadRequest,
    ) -> BackendResult<ContentReadResponse> {
        match self.requests.lock() {
            Ok(mut requests) => requests.push(request.clone()),
            Err(poisoned) => poisoned.into_inner().push(request.clone()),
        }
        self.started.notify_waiters();
        self.release.notified().await;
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
                usize::try_from(range.length()).map_err(|_| {
                    CloudBackendError::new(CloudBackendErrorKind::Internal)
                })?
            ]),
            request.expected_size(),
        )
        .map_err(|_| CloudBackendError::new(CloudBackendErrorKind::InvalidResponse))
    }
}

#[path = "connection_contract/callbacks.rs"]
mod callbacks;
#[path = "connection_contract/requests.rs"]
mod requests;
#[path = "connection_contract/sessions.rs"]
mod sessions;
#[path = "connection_contract/transfers.rs"]
mod transfers;
