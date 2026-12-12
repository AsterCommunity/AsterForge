//! Native CFAPI terminal operations: preflight acks, fetch transfer/failure, progress, restart.

use std::{ffi::c_void, mem::size_of, ptr};

use windows::Win32::{
    Foundation::{
        NTSTATUS, STATUS_CLOUD_FILE_ACCESS_DENIED, STATUS_CLOUD_FILE_AUTHENTICATION_FAILED,
        STATUS_CLOUD_FILE_INSUFFICIENT_RESOURCES, STATUS_CLOUD_FILE_INVALID_REQUEST,
        STATUS_CLOUD_FILE_NETWORK_UNAVAILABLE, STATUS_CLOUD_FILE_NOT_IN_SYNC,
        STATUS_CLOUD_FILE_NOT_SUPPORTED, STATUS_CLOUD_FILE_PROVIDER_TERMINATED,
        STATUS_CLOUD_FILE_UNSUCCESSFUL, STATUS_SUCCESS,
    },
    Storage::{
        CloudFilters::{
            CF_CALLBACK_INFO, CF_CALLBACK_PARAMETERS, CF_CALLBACK_PARAMETERS_0_1,
            CF_CONNECTION_KEY, CF_FS_METADATA, CF_OPERATION_ACK_DATA_FLAG_NONE,
            CF_OPERATION_ACK_DEHYDRATE_FLAG_NONE, CF_OPERATION_ACK_DELETE_FLAG_NONE,
            CF_OPERATION_ACK_RENAME_FLAG_NONE, CF_OPERATION_INFO, CF_OPERATION_PARAMETERS,
            CF_OPERATION_PARAMETERS_0, CF_OPERATION_PARAMETERS_0_0, CF_OPERATION_PARAMETERS_0_2,
            CF_OPERATION_PARAMETERS_0_3, CF_OPERATION_PARAMETERS_0_5, CF_OPERATION_PARAMETERS_0_6,
            CF_OPERATION_PARAMETERS_0_7, CF_OPERATION_RESTART_HYDRATION_FLAG_MARK_IN_SYNC,
            CF_OPERATION_RESTART_HYDRATION_FLAG_NONE, CF_OPERATION_TRANSFER_DATA_FLAG_NONE,
            CF_OPERATION_TYPE_ACK_DATA, CF_OPERATION_TYPE_ACK_DEHYDRATE,
            CF_OPERATION_TYPE_ACK_DELETE, CF_OPERATION_TYPE_ACK_RENAME,
            CF_OPERATION_TYPE_RESTART_HYDRATION, CF_OPERATION_TYPE_TRANSFER_DATA, CfExecute,
            CfReportProviderProgress,
        },
        FileSystem::FILE_BASIC_INFO,
    },
};

use super::{
    ACK_DATA_PARAMETERS_SIZE, ACK_DEHYDRATE_PARAMETERS_SIZE, ACK_DELETE_PARAMETERS_SIZE,
    ACK_RENAME_PARAMETERS_SIZE, PreflightKind, RESTART_HYDRATION_PARAMETERS_SIZE,
    TRANSFER_DATA_PARAMETERS_SIZE, invalid_callback,
    snapshot::{read_callback_info, read_fetch_parameters},
};
use crate::{
    CFAPI_FILE_IDENTITY_MAX_BYTES, Result, WindowsCallbackRange, WindowsCallbackRequest,
    WindowsCloudFilesError, WindowsConnectionKey, WindowsFetchDataCorrelation,
    WindowsFetchDataFailure, WindowsFetchDataProgress, WindowsFetchDataSnapshot,
    WindowsFetchDataTransfer, WindowsFileIdentity, WindowsPreflightSnapshot, WindowsRequestKey,
    WindowsRestartHydration, WindowsTransferKey,
};

pub(super) fn fail_fetch_request(
    request: &mut WindowsCallbackRequest,
    failure: WindowsFetchDataFailure,
) {
    if let WindowsCallbackRequest::FetchData(fetch) = request {
        #[expect(
            clippy::let_underscore_must_use,
            reason = "a CFAPI callback returns nothing, so a failed completion has nowhere to go; \
                      CFAPI times the operation out"
        )]
        let _ = fetch.fail_inner(failure);
    }
}

pub(super) fn fail_preflight_request(
    request: &mut WindowsCallbackRequest,
    failure: WindowsFetchDataFailure,
) {
    if let WindowsCallbackRequest::Preflight(preflight) = request {
        #[expect(
            clippy::let_underscore_must_use,
            reason = "a CFAPI callback returns nothing, so a failed completion has nowhere to go; \
                      CFAPI times the operation out"
        )]
        let _ = preflight.acknowledge_inner(PreflightVerdict::Deny(failure));
    }
}

/// The product's answer to a preflight callback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PreflightVerdict {
    Approve,
    Deny(WindowsFetchDataFailure),
}

pub(crate) fn complete_preflight(
    snapshot: &WindowsPreflightSnapshot,
    verdict: PreflightVerdict,
) -> Result<()> {
    let status = match verdict {
        PreflightVerdict::Approve => STATUS_SUCCESS,
        PreflightVerdict::Deny(failure) => failure_status(failure),
    };
    let kind = match snapshot {
        WindowsPreflightSnapshot::ValidateData { .. } => PreflightKind::ValidateData,
        WindowsPreflightSnapshot::Dehydrate { .. } => PreflightKind::Dehydrate,
        WindowsPreflightSnapshot::Delete { .. } => PreflightKind::Delete,
        WindowsPreflightSnapshot::Rename { .. } => PreflightKind::Rename,
    };
    let info = snapshot.info();
    #[expect(
        clippy::map_err_ignore,
        reason = "`TryFromIntError` says only that the value does not fit, which the error says"
    )]
    let validation_range = match snapshot {
        WindowsPreflightSnapshot::ValidateData { range, .. } => Some((
            i64::try_from(range.offset())
                .map_err(|_| invalid_callback("validation offset exceeds i64"))?,
            match range.length() {
                crate::WindowsCallbackRangeLength::Exact(length) => i64::try_from(length)
                    .map_err(|_| invalid_callback("validation length exceeds i64"))?,
                crate::WindowsCallbackRangeLength::ToEnd => -1,
            },
        )),
        WindowsPreflightSnapshot::Dehydrate { .. }
        | WindowsPreflightSnapshot::Delete { .. }
        | WindowsPreflightSnapshot::Rename { .. } => None,
    };
    execute_preflight_ack(
        info.connection_key(),
        info.transfer_key(),
        info.request_key(),
        kind,
        Some(info.file_identity()),
        validation_range,
        status,
    )
    .map_err(Into::into)
}

pub(super) unsafe fn fail_preflight_from_raw(
    callback_info: *const CF_CALLBACK_INFO,
    kind: PreflightKind,
) {
    // SAFETY: the registered trampoline retains callback info through this call and the reader
    // validates `StructSize` before copying the complete structure.
    let Ok(info) = (unsafe { read_callback_info(callback_info) }) else {
        return;
    };
    #[expect(
        clippy::let_underscore_must_use,
        reason = "a CFAPI callback returns nothing, so a failed completion has nowhere to go; \
                  CFAPI times the operation out"
    )]
    let _ = execute_preflight_ack(
        WindowsConnectionKey::new(info.ConnectionKey.0),
        WindowsTransferKey::new(info.TransferKey),
        WindowsRequestKey::new(info.RequestKey),
        kind,
        None,
        None,
        STATUS_CLOUD_FILE_INVALID_REQUEST,
    );
}

pub(crate) fn complete_fetch_failure(
    snapshot: &WindowsFetchDataSnapshot,
    failure: WindowsFetchDataFailure,
) -> Result<()> {
    fail_fetch_snapshot(snapshot, failure_status(failure)).map_err(Into::into)
}

pub(crate) fn complete_fetch_success(
    snapshot: &WindowsFetchDataSnapshot,
    transfer: &WindowsFetchDataTransfer,
) -> Result<()> {
    let info = snapshot.info();
    execute_fetch_transfer(
        info.connection_key(),
        info.transfer_key(),
        info.request_key(),
        transfer.bytes().as_ptr().cast(),
        transfer.offset(),
        transfer.length(),
        STATUS_SUCCESS,
    )
    .map_err(Into::into)
}

pub(crate) fn report_fetch_progress(
    correlation: WindowsFetchDataCorrelation,
    progress: WindowsFetchDataProgress,
) -> Result<()> {
    let (total, completed) = progress.as_cfapi();
    // SAFETY: keys and signed progress values were copied and validated from the active callback
    // snapshot; this call retains no Rust pointer or reference.
    unsafe {
        CfReportProviderProgress(
            CF_CONNECTION_KEY(correlation.connection_key().get()),
            correlation.transfer_key().get(),
            total,
            completed,
        )
    }
    .map_err(Into::into)
}

pub(crate) fn restart_fetch_hydration(
    snapshot: &WindowsFetchDataSnapshot,
    replacement: &WindowsRestartHydration,
) -> Result<()> {
    let info = snapshot.info();
    let metadata = replacement.metadata().map(native_fs_metadata);
    let identity = replacement.identity();
    #[expect(
        clippy::map_err_ignore,
        reason = "`TryFromIntError` says only that the value does not fit, which the error says"
    )]
    let identity_length = match identity {
        Some(identity) => u32::try_from(identity.len()).map_err(|_| {
            WindowsCloudFilesError::FileIdentityTooLarge {
                actual: identity.len(),
                maximum: CFAPI_FILE_IDENTITY_MAX_BYTES,
            }
        })?,
        None => 0,
    };
    let operation_info = CF_OPERATION_INFO {
        StructSize: u32::try_from(size_of::<CF_OPERATION_INFO>()).unwrap_or(u32::MAX),
        Type: CF_OPERATION_TYPE_RESTART_HYDRATION,
        ConnectionKey: CF_CONNECTION_KEY(info.connection_key().get()),
        TransferKey: info.transfer_key().get(),
        CorrelationVector: ptr::null(),
        SyncStatus: ptr::null(),
        RequestKey: info.request_key().get(),
    };
    let restart = CF_OPERATION_PARAMETERS_0_3 {
        Flags: if replacement.should_mark_in_sync() {
            CF_OPERATION_RESTART_HYDRATION_FLAG_MARK_IN_SYNC
        } else {
            CF_OPERATION_RESTART_HYDRATION_FLAG_NONE
        },
        FsMetadata: metadata.as_ref().map_or(ptr::null(), ptr::from_ref),
        FileIdentity: identity.map_or(ptr::null(), |identity| identity.as_bytes().as_ptr().cast()),
        FileIdentityLength: identity_length,
    };
    let mut operation_parameters = CF_OPERATION_PARAMETERS {
        ParamSize: u32::try_from(RESTART_HYDRATION_PARAMETERS_SIZE).unwrap_or(u32::MAX),
        Anonymous: CF_OPERATION_PARAMETERS_0 {
            RestartHydration: restart,
        },
    };
    // SAFETY: all operation fields are initialized for `RESTART_HYDRATION`; optional metadata and
    // identity are owned by this stack frame and remain alive through the synchronous call. CFAPI
    // retains no pointer passed by this operation.
    unsafe { CfExecute(&raw const operation_info, &raw mut operation_parameters) }
        .map_err(Into::into)
}

fn native_fs_metadata(metadata: crate::WindowsPlaceholderMetadata) -> CF_FS_METADATA {
    let times = metadata.times();
    CF_FS_METADATA {
        BasicInfo: FILE_BASIC_INFO {
            CreationTime: times.creation,
            LastAccessTime: times.last_access,
            LastWriteTime: times.last_write,
            ChangeTime: times.change,
            FileAttributes: metadata.file_attributes(),
        },
        FileSize: metadata.file_size(),
    }
}

fn execute_preflight_ack(
    connection_key: WindowsConnectionKey,
    transfer_key: WindowsTransferKey,
    request_key: WindowsRequestKey,
    kind: PreflightKind,
    identity: Option<&WindowsFileIdentity>,
    validation_range: Option<(i64, i64)>,
    status: NTSTATUS,
) -> windows::core::Result<()> {
    let operation_info = CF_OPERATION_INFO {
        StructSize: u32::try_from(size_of::<CF_OPERATION_INFO>()).unwrap_or(u32::MAX),
        Type: match kind {
            PreflightKind::ValidateData => CF_OPERATION_TYPE_ACK_DATA,
            PreflightKind::Dehydrate => CF_OPERATION_TYPE_ACK_DEHYDRATE,
            PreflightKind::Delete => CF_OPERATION_TYPE_ACK_DELETE,
            PreflightKind::Rename => CF_OPERATION_TYPE_ACK_RENAME,
        },
        ConnectionKey: CF_CONNECTION_KEY(connection_key.get()),
        TransferKey: transfer_key.get(),
        CorrelationVector: ptr::null(),
        SyncStatus: ptr::null(),
        RequestKey: request_key.get(),
    };
    let mut operation_parameters = match kind {
        PreflightKind::ValidateData => {
            let (offset, length) = validation_range.unwrap_or((0, -1));
            CF_OPERATION_PARAMETERS {
                ParamSize: u32::try_from(ACK_DATA_PARAMETERS_SIZE).unwrap_or(u32::MAX),
                Anonymous: CF_OPERATION_PARAMETERS_0 {
                    AckData: CF_OPERATION_PARAMETERS_0_2 {
                        Flags: CF_OPERATION_ACK_DATA_FLAG_NONE,
                        CompletionStatus: status,
                        Offset: offset,
                        Length: length,
                    },
                },
            }
        }
        PreflightKind::Dehydrate => {
            let identity_length = identity
                .and_then(|identity| u32::try_from(identity.len()).ok())
                .unwrap_or(0);
            CF_OPERATION_PARAMETERS {
                ParamSize: u32::try_from(ACK_DEHYDRATE_PARAMETERS_SIZE).unwrap_or(u32::MAX),
                Anonymous: CF_OPERATION_PARAMETERS_0 {
                    AckDehydrate: CF_OPERATION_PARAMETERS_0_5 {
                        Flags: CF_OPERATION_ACK_DEHYDRATE_FLAG_NONE,
                        CompletionStatus: status,
                        FileIdentity: identity
                            .map_or(ptr::null(), |identity| identity.as_bytes().as_ptr().cast()),
                        FileIdentityLength: identity_length,
                    },
                },
            }
        }
        PreflightKind::Delete => CF_OPERATION_PARAMETERS {
            ParamSize: u32::try_from(ACK_DELETE_PARAMETERS_SIZE).unwrap_or(u32::MAX),
            Anonymous: CF_OPERATION_PARAMETERS_0 {
                AckDelete: CF_OPERATION_PARAMETERS_0_7 {
                    Flags: CF_OPERATION_ACK_DELETE_FLAG_NONE,
                    CompletionStatus: status,
                },
            },
        },
        PreflightKind::Rename => CF_OPERATION_PARAMETERS {
            ParamSize: u32::try_from(ACK_RENAME_PARAMETERS_SIZE).unwrap_or(u32::MAX),
            Anonymous: CF_OPERATION_PARAMETERS_0 {
                AckRename: CF_OPERATION_PARAMETERS_0_6 {
                    Flags: CF_OPERATION_ACK_RENAME_FLAG_NONE,
                    CompletionStatus: status,
                },
            },
        },
    };
    // SAFETY: the operation type and active parameter union member match `kind`; optional identity
    // bytes are owned by the callback snapshot and remain alive for the synchronous native call.
    unsafe { CfExecute(&raw const operation_info, &raw mut operation_parameters) }
}

pub(super) fn fail_fetch_snapshot(
    snapshot: &WindowsFetchDataSnapshot,
    status: NTSTATUS,
) -> windows::core::Result<()> {
    let info = snapshot.info();
    let Some((offset, length)) = failure_range(snapshot.required_range(), info.file_size()) else {
        return Err(windows::core::Error::from_hresult(
            windows::Win32::Foundation::ERROR_INVALID_PARAMETER.into(),
        ));
    };
    execute_fetch_failure(
        info.connection_key(),
        info.transfer_key(),
        info.request_key(),
        offset,
        length,
        status,
    )
}

pub(super) unsafe fn fail_fetch_from_raw(
    callback_info: *const CF_CALLBACK_INFO,
    callback_parameters: *const CF_CALLBACK_PARAMETERS,
    status: NTSTATUS,
) {
    // SAFETY: this helper runs before the registered FETCH_DATA trampoline returns, so CFAPI keeps
    // the callback-info allocation readable for its reported `StructSize`.
    let Ok(info) = (unsafe { read_callback_info(callback_info) }) else {
        return;
    };
    // SAFETY: identical callback lifetime; the reader validates `ParamSize` before copying the
    // active FetchData member. A malformed parameter falls back to a conservative failure range.
    let fetch = unsafe { read_fetch_parameters(callback_parameters) }.ok();
    let (offset, length) = raw_failure_range(&info, fetch.as_ref());
    #[expect(
        clippy::let_underscore_must_use,
        reason = "a CFAPI callback returns nothing, so a failed completion has nowhere to go; \
                  CFAPI times the operation out"
    )]
    let _ = execute_fetch_failure(
        WindowsConnectionKey::new(info.ConnectionKey.0),
        WindowsTransferKey::new(info.TransferKey),
        WindowsRequestKey::new(info.RequestKey),
        offset,
        length,
        status,
    );
}

fn execute_fetch_failure(
    connection_key: WindowsConnectionKey,
    transfer_key: WindowsTransferKey,
    request_key: WindowsRequestKey,
    offset: i64,
    length: i64,
    status: NTSTATUS,
) -> windows::core::Result<()> {
    execute_fetch_transfer(
        connection_key,
        transfer_key,
        request_key,
        ptr::null(),
        offset,
        length,
        status,
    )
}

fn execute_fetch_transfer(
    connection_key: WindowsConnectionKey,
    transfer_key: WindowsTransferKey,
    request_key: WindowsRequestKey,
    buffer: *const c_void,
    offset: i64,
    length: i64,
    status: NTSTATUS,
) -> windows::core::Result<()> {
    let (operation_info, mut operation_parameters) = fetch_transfer_operation(
        connection_key,
        transfer_key,
        request_key,
        buffer,
        offset,
        length,
        status,
    );
    // SAFETY: both operation structures are fully initialized for one synchronous
    // `TRANSFER_DATA`. A non-null buffer belongs to the caller-owned transfer and remains alive
    // until `CfExecute` returns; failure paths pass null. No native pointer escapes the call.
    unsafe { CfExecute(&raw const operation_info, &raw mut operation_parameters) }
}

pub(super) fn fetch_transfer_operation(
    connection_key: WindowsConnectionKey,
    transfer_key: WindowsTransferKey,
    request_key: WindowsRequestKey,
    buffer: *const c_void,
    offset: i64,
    length: i64,
    status: NTSTATUS,
) -> (CF_OPERATION_INFO, CF_OPERATION_PARAMETERS) {
    let operation_info = CF_OPERATION_INFO {
        StructSize: u32::try_from(size_of::<CF_OPERATION_INFO>()).unwrap_or(u32::MAX),
        Type: CF_OPERATION_TYPE_TRANSFER_DATA,
        ConnectionKey: CF_CONNECTION_KEY(connection_key.get()),
        TransferKey: transfer_key.get(),
        CorrelationVector: ptr::null(),
        SyncStatus: ptr::null(),
        RequestKey: request_key.get(),
    };
    let transfer_data = CF_OPERATION_PARAMETERS_0_0 {
        Flags: CF_OPERATION_TRANSFER_DATA_FLAG_NONE,
        CompletionStatus: status,
        Buffer: buffer,
        Offset: offset,
        Length: length,
    };
    let operation_parameters = CF_OPERATION_PARAMETERS {
        ParamSize: u32::try_from(TRANSFER_DATA_PARAMETERS_SIZE).unwrap_or(u32::MAX),
        Anonymous: CF_OPERATION_PARAMETERS_0 {
            TransferData: transfer_data,
        },
    };
    (operation_info, operation_parameters)
}

pub(super) const fn failure_status(failure: WindowsFetchDataFailure) -> NTSTATUS {
    match failure {
        WindowsFetchDataFailure::InvalidRequest => STATUS_CLOUD_FILE_INVALID_REQUEST,
        WindowsFetchDataFailure::InsufficientResources => STATUS_CLOUD_FILE_INSUFFICIENT_RESOURCES,
        WindowsFetchDataFailure::ProviderTerminated => STATUS_CLOUD_FILE_PROVIDER_TERMINATED,
        WindowsFetchDataFailure::AuthenticationFailed => STATUS_CLOUD_FILE_AUTHENTICATION_FAILED,
        WindowsFetchDataFailure::AccessDenied => STATUS_CLOUD_FILE_ACCESS_DENIED,
        WindowsFetchDataFailure::NotInSync => STATUS_CLOUD_FILE_NOT_IN_SYNC,
        WindowsFetchDataFailure::NetworkUnavailable => STATUS_CLOUD_FILE_NETWORK_UNAVAILABLE,
        WindowsFetchDataFailure::NotSupported => STATUS_CLOUD_FILE_NOT_SUPPORTED,
        WindowsFetchDataFailure::Cancelled => {
            windows::Win32::Foundation::STATUS_CLOUD_FILE_REQUEST_CANCELED
        }
        WindowsFetchDataFailure::Unsuccessful => STATUS_CLOUD_FILE_UNSUCCESSFUL,
    }
}

fn failure_range(range: WindowsCallbackRange, file_size: u64) -> Option<(i64, i64)> {
    let offset = i64::try_from(range.offset()).ok()?;
    let length = match range.length() {
        crate::WindowsCallbackRangeLength::Exact(length) => i64::try_from(length).ok()?,
        crate::WindowsCallbackRangeLength::ToEnd => {
            i64::try_from(file_size.checked_sub(range.offset())?).ok()?
        }
    };
    (length > 0).then_some((offset, length))
}

fn raw_failure_range(
    info: &CF_CALLBACK_INFO,
    fetch: Option<&CF_CALLBACK_PARAMETERS_0_1>,
) -> (i64, i64) {
    if let Some(fetch) = fetch
        && let Ok(range) =
            WindowsCallbackRange::from_cfapi(fetch.RequiredFileOffset, fetch.RequiredLength)
        && let Ok(file_size) = u64::try_from(info.FileSize)
        && let Some(range) = failure_range(range, file_size)
    {
        return range;
    }
    (0, info.FileSize.max(4096))
}
