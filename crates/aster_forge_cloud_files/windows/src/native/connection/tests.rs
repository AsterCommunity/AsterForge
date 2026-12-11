#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    reason = "test code: a panic fails the test"
)]
use std::{
    ffi::{OsStr, OsString},
    mem::size_of,
    path::Path,
    ptr,
    sync::mpsc::sync_channel,
};

use aster_forge_cloud_files_core::{
    CloudItemId, CloudItemKey, CloudNamespaceId, CloudRootId, CloudScope,
};
use windows::Win32::{
    Foundation::{
        STATUS_CLOUD_FILE_ACCESS_DENIED, STATUS_CLOUD_FILE_AUTHENTICATION_FAILED,
        STATUS_CLOUD_FILE_INSUFFICIENT_RESOURCES, STATUS_CLOUD_FILE_INVALID_REQUEST,
        STATUS_CLOUD_FILE_NETWORK_UNAVAILABLE, STATUS_CLOUD_FILE_NOT_IN_SYNC,
        STATUS_CLOUD_FILE_NOT_SUPPORTED, STATUS_CLOUD_FILE_PROVIDER_TERMINATED,
        STATUS_CLOUD_FILE_UNSUCCESSFUL, STATUS_SUCCESS,
    },
    Storage::CloudFilters::{
        CF_CALLBACK_CANCEL_FLAGS, CF_CALLBACK_DEHYDRATION_REASON, CF_CALLBACK_FETCH_DATA_FLAGS,
        CF_CALLBACK_INFO, CF_CALLBACK_PARAMETERS_0, CF_CALLBACK_PARAMETERS_0_0_0,
        CF_CALLBACK_PARAMETERS_0_8, CF_CALLBACK_PARAMETERS_0_10,
        CF_CALLBACK_TYPE_CANCEL_FETCH_DATA, CF_CALLBACK_TYPE_FETCH_DATA, CF_CALLBACK_TYPE_NONE,
        CF_CALLBACK_TYPE_NOTIFY_DEHYDRATE, CF_CALLBACK_TYPE_NOTIFY_DEHYDRATE_COMPLETION,
        CF_CALLBACK_TYPE_NOTIFY_DELETE, CF_CALLBACK_TYPE_NOTIFY_DELETE_COMPLETION,
        CF_CALLBACK_TYPE_NOTIFY_RENAME, CF_CALLBACK_TYPE_NOTIFY_RENAME_COMPLETION,
        CF_CALLBACK_TYPE_VALIDATE_DATA, CF_OPERATION_INFO, CF_OPERATION_TRANSFER_DATA_FLAG_NONE,
        CF_PROCESS_INFO,
    },
};

use super::*;
use super::{
    completion::{failure_status, fetch_transfer_operation},
    snapshot::{
        copy_optional_wide, copy_process_info, read_callback_info, read_callback_member,
        read_cancel_fetch_parameters, read_fetch_parameters, snapshot_info,
    },
};
use crate::{
    WindowsCallbackInfoSnapshot, WindowsFetchDataFailure, WindowsFileIdentity, WindowsRequestKey,
    WindowsSyncRootIdentity, WindowsTransferKey,
};

fn generation(value: u64) -> SessionGeneration {
    SessionGeneration::new(value).expect("test generation must be non-zero")
}

fn scope() -> CloudScope {
    CloudScope::new(
        CloudNamespaceId::new("namespace").expect("namespace fixture must be valid"),
        CloudRootId::new("root").expect("root fixture must be valid"),
    )
}

fn item_key() -> CloudItemKey {
    CloudItemKey::new(
        scope(),
        CloudItemId::new("item").expect("item fixture must be valid"),
    )
}

fn wide(value: &str) -> Vec<u16> {
    OsStr::new(value)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

#[repr(C)]
struct AlignedHeader<T> {
    header: u32,
    alignment: [T; 0],
}

impl<T> AlignedHeader<T> {
    const fn new(header: u32) -> Self {
        Self {
            header,
            alignment: [],
        }
    }

    fn as_ptr(&self) -> *const T {
        ptr::from_ref(self).cast()
    }

    fn as_mut_ptr(&mut self) -> *mut T {
        ptr::from_mut(self).cast()
    }
}

fn initialized_header<T>(header: u32) -> AlignedHeader<T> {
    assert!(size_of::<T>() >= size_of::<u32>());
    AlignedHeader::new(header)
}

fn assert_process_snapshot(snapshot: &WindowsCallbackInfoSnapshot) {
    let process = snapshot
        .process()
        .expect("process snapshot must be present");
    assert_eq!(
        process.image_path.as_deref(),
        Some(Path::new(r"C:\fixture.exe"))
    );
    assert_eq!(process.package_name.as_deref(), Some(OsStr::new("package")));
    assert_eq!(
        process.application_id.as_deref(),
        Some(OsStr::new("application"))
    );
    assert_eq!(
        process.command_line.as_deref(),
        Some(OsStr::new("fixture.exe --test"))
    );
}

#[test]
fn failed_disconnect_closes_ingress_and_remains_retryable() {
    let (sender, receiver) = sync_channel(1);
    let session = WindowsConnectionSession::new(generation(1));
    let waiters = WindowsFetchDataWaiterRegistry::new();
    let context = Box::new(CallbackContext {
        session: session.clone(),
        ingress: CallbackIngress::new(sender),
        waiters: waiters.clone(),
    });
    let mut connection = WindowsSyncRootConnection {
        connection_key: WindowsConnectionKey::new(7),
        session,
        waiters,
        context: Some(context),
        disconnect_state: DisconnectState::Connected,
    };

    let error = connection
        .disconnect_with(|_| {
            Err(WindowsCloudFilesError::InvalidSyncRootPath {
                reason: "synthetic disconnect failure",
            })
        })
        .expect_err("first synthetic disconnect should fail");
    assert!(matches!(
        error,
        WindowsCloudFilesError::InvalidSyncRootPath {
            reason: "synthetic disconnect failure"
        }
    ));
    assert_eq!(
        connection.disconnect_state,
        DisconnectState::RetryableFailure
    );
    assert!(connection.context.is_some());
    assert!(matches!(
        receiver.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Disconnected)
    ));

    assert_eq!(
        connection
            .disconnect_with(|_| Ok(()))
            .expect("retry should succeed"),
        WindowsDisconnectOutcome::Disconnected
    );
    assert_eq!(connection.disconnect_state, DisconnectState::Disconnected);
    assert!(connection.context.is_none());
    assert_eq!(
        connection
            .disconnect_with(|_| unreachable!("disconnected state must skip native retry"))
            .expect("repeated disconnect should be idempotent"),
        WindowsDisconnectOutcome::AlreadyDisconnected
    );
}

#[test]
fn callback_parameter_sizes_include_real_union_padding() {
    assert_eq!(
        FETCH_PARAMETERS_SIZE,
        offset_of!(CF_CALLBACK_PARAMETERS, Anonymous) + size_of::<CF_CALLBACK_PARAMETERS_0_1>()
    );
    assert_eq!(
        CANCEL_FETCH_PARAMETERS_SIZE,
        offset_of!(CF_CALLBACK_PARAMETERS, Anonymous)
            + offset_of!(CF_CALLBACK_PARAMETERS_0_0, Anonymous)
            + size_of::<CF_CALLBACK_PARAMETERS_0_0_0_0>()
    );
    assert_eq!(
        TRANSFER_DATA_PARAMETERS_SIZE,
        offset_of!(CF_OPERATION_PARAMETERS, Anonymous) + size_of::<CF_OPERATION_PARAMETERS_0_0>()
    );
    assert!(CALLBACK_PARAMETERS_UNION_OFFSET >= size_of::<u32>());
    assert!(OPERATION_PARAMETERS_UNION_OFFSET >= size_of::<u32>());
}

#[test]
fn callback_table_registers_hydration_validation_and_mutation_notifications() {
    let actual = CALLBACK_TABLE
        .iter()
        .map(|registration| registration.Type)
        .collect::<Vec<_>>();
    assert_eq!(
        actual,
        vec![
            CF_CALLBACK_TYPE_FETCH_DATA,
            CF_CALLBACK_TYPE_CANCEL_FETCH_DATA,
            CF_CALLBACK_TYPE_VALIDATE_DATA,
            CF_CALLBACK_TYPE_NOTIFY_DEHYDRATE,
            CF_CALLBACK_TYPE_NOTIFY_DEHYDRATE_COMPLETION,
            CF_CALLBACK_TYPE_NOTIFY_DELETE,
            CF_CALLBACK_TYPE_NOTIFY_DELETE_COMPLETION,
            CF_CALLBACK_TYPE_NOTIFY_RENAME,
            CF_CALLBACK_TYPE_NOTIFY_RENAME_COMPLETION,
            CF_CALLBACK_TYPE_NONE,
        ]
    );
    assert!(
        CALLBACK_TABLE[..CALLBACK_TABLE.len() - 1]
            .iter()
            .all(|registration| registration.Callback.is_some())
    );
    assert!(CALLBACK_TABLE.last().unwrap().Callback.is_none());
}

#[test]
fn generic_callback_member_reader_validates_exact_union_extent() {
    let truncated = initialized_header::<CF_CALLBACK_PARAMETERS>(
        u32::try_from(CALLBACK_PARAMETERS_UNION_OFFSET)
            .expect("callback union offset should fit u32"),
    );
    // SAFETY: only the aligned leading `ParamSize` is initialized; the reader must reject it
    // before copying the requested union member.
    let result = unsafe { read_callback_member::<CF_CALLBACK_PARAMETERS_0_10>(truncated.as_ptr()) };
    assert!(matches!(
        result,
        Err(WindowsCloudFilesError::InvalidCallbackSnapshot {
            reason: "callback parameter member is truncated"
        })
    ));

    let expected = CF_CALLBACK_PARAMETERS_0_8 {
        Flags: windows::Win32::Storage::CloudFilters::CF_CALLBACK_DELETE_FLAGS(i32::MIN),
    };
    let parameters = CF_CALLBACK_PARAMETERS {
        ParamSize: u32::try_from(
            CALLBACK_PARAMETERS_UNION_OFFSET + size_of::<CF_CALLBACK_PARAMETERS_0_8>(),
        )
        .expect("delete member extent should fit u32"),
        Anonymous: CF_CALLBACK_PARAMETERS_0 { Delete: expected },
    };
    // SAFETY: this test provides a complete initialized Delete member with exact `ParamSize`.
    let actual =
        unsafe { read_callback_member::<CF_CALLBACK_PARAMETERS_0_8>(&raw const parameters) }
            .expect("complete member should decode");
    assert_eq!(actual, expected);
}

#[test]
fn transfer_operation_preserves_success_buffer_keys_range_and_exact_param_size() {
    let bytes = [0x5a_u8; 4096];
    let (info, parameters) = fetch_transfer_operation(
        WindowsConnectionKey::new(i64::MIN),
        WindowsTransferKey::new(-42),
        WindowsRequestKey::new(i64::MAX),
        bytes.as_ptr().cast(),
        4096,
        4096,
        STATUS_SUCCESS,
    );

    assert_eq!(
        info.StructSize,
        u32::try_from(size_of::<CF_OPERATION_INFO>())
            .expect("operation structure size must fit u32")
    );
    assert_eq!(info.ConnectionKey.0, i64::MIN);
    assert_eq!(info.TransferKey, -42);
    assert_eq!(info.RequestKey, i64::MAX);
    assert_eq!(
        parameters.ParamSize,
        u32::try_from(TRANSFER_DATA_PARAMETERS_SIZE).expect("transfer parameter size must fit u32")
    );
    // SAFETY: `fetch_transfer_operation` initialized the active union member as TransferData.
    let transfer = unsafe { parameters.Anonymous.TransferData };
    assert_eq!(transfer.Buffer, bytes.as_ptr().cast());
    assert_eq!(transfer.Offset, 4096);
    assert_eq!(transfer.Length, 4096);
    assert_eq!(transfer.CompletionStatus, STATUS_SUCCESS);
    assert_eq!(transfer.Flags, CF_OPERATION_TRANSFER_DATA_FLAG_NONE);
}

#[test]
fn transfer_operation_uses_null_buffer_for_terminal_failure() {
    let (_, parameters) = fetch_transfer_operation(
        WindowsConnectionKey::new(1),
        WindowsTransferKey::new(2),
        WindowsRequestKey::new(3),
        ptr::null(),
        0,
        4096,
        STATUS_CLOUD_FILE_INVALID_REQUEST,
    );
    // SAFETY: `fetch_transfer_operation` initialized the active union member as TransferData.
    let transfer = unsafe { parameters.Anonymous.TransferData };
    assert!(transfer.Buffer.is_null());
    assert_eq!(transfer.CompletionStatus, STATUS_CLOUD_FILE_INVALID_REQUEST);
}

#[test]
fn fetch_failure_classifications_map_to_exact_native_statuses() {
    let cases = [
        (
            WindowsFetchDataFailure::InvalidRequest,
            STATUS_CLOUD_FILE_INVALID_REQUEST,
        ),
        (
            WindowsFetchDataFailure::InsufficientResources,
            STATUS_CLOUD_FILE_INSUFFICIENT_RESOURCES,
        ),
        (
            WindowsFetchDataFailure::ProviderTerminated,
            STATUS_CLOUD_FILE_PROVIDER_TERMINATED,
        ),
        (
            WindowsFetchDataFailure::AuthenticationFailed,
            STATUS_CLOUD_FILE_AUTHENTICATION_FAILED,
        ),
        (
            WindowsFetchDataFailure::AccessDenied,
            STATUS_CLOUD_FILE_ACCESS_DENIED,
        ),
        (
            WindowsFetchDataFailure::NotInSync,
            STATUS_CLOUD_FILE_NOT_IN_SYNC,
        ),
        (
            WindowsFetchDataFailure::NetworkUnavailable,
            STATUS_CLOUD_FILE_NETWORK_UNAVAILABLE,
        ),
        (
            WindowsFetchDataFailure::NotSupported,
            STATUS_CLOUD_FILE_NOT_SUPPORTED,
        ),
        (
            WindowsFetchDataFailure::Cancelled,
            windows::Win32::Foundation::STATUS_CLOUD_FILE_REQUEST_CANCELED,
        ),
        (
            WindowsFetchDataFailure::Unsuccessful,
            STATUS_CLOUD_FILE_UNSUCCESSFUL,
        ),
    ];
    for (failure, status) in cases {
        assert_eq!(failure_status(failure), status);
    }
}

#[test]
fn fetch_parameter_reader_rejects_header_only_and_copies_exact_member() {
    let header_only = initialized_header::<CF_CALLBACK_PARAMETERS>(
        u32::try_from(CALLBACK_PARAMETERS_UNION_OFFSET)
            .expect("callback parameter offset must fit u32"),
    );
    // SAFETY: only the aligned leading `ParamSize` is initialized. The reader must reject it
    // before attempting any full-structure or union-member read.
    let truncated = unsafe { read_fetch_parameters(header_only.as_ptr()) };
    assert!(matches!(
        truncated,
        Err(WindowsCloudFilesError::InvalidCallbackSnapshot {
            reason: "FETCH_DATA parameter size is truncated"
        })
    ));

    let expected = CF_CALLBACK_PARAMETERS_0_1 {
        Flags: CF_CALLBACK_FETCH_DATA_FLAGS(-1),
        RequiredFileOffset: 4,
        RequiredLength: 8,
        OptionalFileOffset: 0,
        OptionalLength: -1,
        LastDehydrationTime: i64::MIN,
        LastDehydrationReason: CF_CALLBACK_DEHYDRATION_REASON(i32::MIN),
    };
    let parameters = CF_CALLBACK_PARAMETERS {
        ParamSize: u32::try_from(FETCH_PARAMETERS_SIZE).expect("fetch parameter size must fit u32"),
        Anonymous: CF_CALLBACK_PARAMETERS_0 {
            FetchData: expected,
        },
    };
    // SAFETY: this test supplies a complete initialized FetchData parameter with an exact
    // `ParamSize`, and the allocation remains alive for the call.
    let actual = unsafe { read_fetch_parameters(&raw const parameters) }
        .expect("complete fetch parameters must decode");
    assert_eq!(actual, expected);
}

#[test]
fn cancel_parameter_reader_rejects_header_only_and_copies_nested_member() {
    let header_only = initialized_header::<CF_CALLBACK_PARAMETERS>(
        u32::try_from(CALLBACK_PARAMETERS_UNION_OFFSET)
            .expect("callback parameter offset must fit u32"),
    );
    // SAFETY: only the aligned leading `ParamSize` is initialized. The reader must reject it
    // before attempting either the cancel flags or nested FetchData read.
    let truncated = unsafe { read_cancel_fetch_parameters(header_only.as_ptr()) };
    assert!(matches!(
        truncated,
        Err(WindowsCloudFilesError::InvalidCallbackSnapshot {
            reason: "CANCEL_FETCH_DATA parameter size is truncated"
        })
    ));

    let expected = CF_CALLBACK_PARAMETERS_0_0_0_0 {
        FileOffset: 16,
        Length: 32,
    };
    let parameters = CF_CALLBACK_PARAMETERS {
        ParamSize: u32::try_from(CANCEL_FETCH_PARAMETERS_SIZE)
            .expect("cancel parameter size must fit u32"),
        Anonymous: CF_CALLBACK_PARAMETERS_0 {
            Cancel: CF_CALLBACK_PARAMETERS_0_0 {
                Flags: CF_CALLBACK_CANCEL_FLAGS(-1),
                Anonymous: CF_CALLBACK_PARAMETERS_0_0_0 {
                    FetchData: expected,
                },
            },
        },
    };
    // SAFETY: this test supplies a complete initialized Cancel.FetchData parameter with an
    // exact `ParamSize`, and the allocation remains alive for the call.
    let (flags, actual) = unsafe { read_cancel_fetch_parameters(&raw const parameters) }
        .expect("complete cancel parameters must decode");
    assert_eq!(flags, -1);
    assert_eq!(actual, expected);
}

#[test]
fn structure_readers_reject_header_only_allocations() {
    let callback_header = u32::try_from(size_of::<u32>()).expect("u32 size must fit u32");
    let callback_info = initialized_header::<CF_CALLBACK_INFO>(callback_header);
    // SAFETY: only the aligned leading `StructSize` is initialized. The reader must reject it
    // before a full-width `CF_CALLBACK_INFO` copy.
    let callback_result = unsafe { read_callback_info(callback_info.as_ptr()) };
    assert!(matches!(
        callback_result,
        Err(WindowsCloudFilesError::InvalidCallbackSnapshot {
            reason: "callback info structure is truncated"
        })
    ));

    let mut process_info = initialized_header::<CF_PROCESS_INFO>(callback_header);
    // SAFETY: only the aligned leading `StructSize` is initialized. The reader must reject it
    // before a full-width `CF_PROCESS_INFO` copy.
    let process_result = unsafe { copy_process_info(process_info.as_mut_ptr()) };
    assert!(matches!(
        process_result,
        Err(WindowsCloudFilesError::InvalidCallbackSnapshot {
            reason: "process info structure is truncated"
        })
    ));
}

#[test]
fn wide_string_copy_is_bounded_and_owned() {
    let mut value = wide("callback-value");
    // SAFETY: `value` is a live NUL-terminated UTF-16 allocation for the call.
    let copied = unsafe { copy_optional_wide(PCWSTR(value.as_ptr())) }
        .expect("valid callback string must copy")
        .expect("non-null callback string must be present");
    value.fill(u16::from(b'x'));
    assert_eq!(copied, OsString::from("callback-value"));

    let unterminated = vec![u16::from(b'x'); MAX_CALLBACK_WIDE_UNITS + 1];
    // SAFETY: the allocation contains exactly every code unit the bounded reader may inspect.
    let result = unsafe { copy_optional_wide(PCWSTR(unterminated.as_ptr())) };
    assert!(matches!(
        result,
        Err(WindowsCloudFilesError::InvalidCallbackSnapshot {
            reason: "callback wide string exceeds 32767 UTF-16 units or lacks a terminator"
        })
    ));
}

#[test]
fn snapshot_info_detaches_context_identities_strings_and_process_data() {
    let (sender, _receiver) = sync_channel(1);
    let mut context = Box::new(CallbackContext {
        session: WindowsConnectionSession::new(generation(7)),
        ingress: CallbackIngress::new(sender),
        waiters: WindowsFetchDataWaiterRegistry::new(),
    });
    let mut sync_root_identity = WindowsSyncRootIdentity::encode(&scope())
        .expect("sync-root identity fixture must encode")
        .as_bytes()
        .to_vec();
    let mut file_identity = WindowsFileIdentity::encode(&item_key())
        .expect("file identity fixture must encode")
        .as_bytes()
        .to_vec();
    let mut volume_guid = wide(r"\\?\Volume{fixture}");
    let mut volume_dos = wide("X:");
    let mut normalized_path = wide(r"\folder\file.txt");
    let mut image_path = wide(r"C:\fixture.exe");
    let mut package_name = wide("package");
    let mut application_id = wide("application");
    let mut command_line = wide("fixture.exe --test");
    let mut process = CF_PROCESS_INFO {
        StructSize: u32::try_from(size_of::<CF_PROCESS_INFO>())
            .expect("process structure size must fit u32"),
        ProcessId: 41,
        ImagePath: PCWSTR(image_path.as_ptr()),
        PackageName: PCWSTR(package_name.as_ptr()),
        ApplicationId: PCWSTR(application_id.as_ptr()),
        CommandLine: PCWSTR(command_line.as_ptr()),
        SessionId: 42,
    };
    let info = CF_CALLBACK_INFO {
        StructSize: u32::try_from(size_of::<CF_CALLBACK_INFO>())
            .expect("callback structure size must fit u32"),
        ConnectionKey: CF_CONNECTION_KEY(-1),
        CallbackContext: (&raw mut *context).cast::<c_void>(),
        VolumeGuidName: PCWSTR(volume_guid.as_ptr()),
        VolumeDosName: PCWSTR(volume_dos.as_ptr()),
        VolumeSerialNumber: 43,
        SyncRootFileId: 44,
        SyncRootIdentity: sync_root_identity.as_ptr().cast(),
        SyncRootIdentityLength: u32::try_from(sync_root_identity.len())
            .expect("sync-root identity length must fit u32"),
        FileId: 45,
        FileSize: 46,
        FileIdentity: file_identity.as_ptr().cast(),
        FileIdentityLength: u32::try_from(file_identity.len())
            .expect("file identity length must fit u32"),
        NormalizedPath: PCWSTR(normalized_path.as_ptr()),
        TransferKey: 47,
        PriorityHint: 15,
        CorrelationVector: ptr::null_mut(),
        ProcessInfo: &raw mut process,
        RequestKey: 48,
    };

    // SAFETY: every pointer in `info` targets a live allocation with the exact reported size,
    // and the Box-backed callback context remains alive for the call.
    let (owned_context, snapshot) =
        unsafe { snapshot_info(&raw const info) }.expect("complete callback info must snapshot");
    sync_root_identity.fill(0);
    file_identity.fill(0);
    volume_guid.fill(0);
    volume_dos.fill(0);
    normalized_path.fill(0);
    image_path.fill(0);
    package_name.fill(0);
    application_id.fill(0);
    command_line.fill(0);
    drop(context);

    assert_eq!(owned_context.session.generation(), generation(7));
    assert_eq!(snapshot.generation(), generation(7));
    assert_eq!(snapshot.connection_key().get(), -1);
    assert_eq!(snapshot.transfer_key().get(), 47);
    assert_eq!(snapshot.request_key().get(), 48);
    assert_eq!(
        snapshot.volume_guid_name(),
        Some(OsStr::new(r"\\?\Volume{fixture}"))
    );
    assert_eq!(snapshot.volume_dos_name(), Some(OsStr::new("X:")));
    assert_eq!(
        snapshot.normalized_path(),
        Some(Path::new(r"\folder\file.txt"))
    );
    assert_eq!(
        snapshot
            .sync_root_identity()
            .decode()
            .expect("scope must decode"),
        scope()
    );
    assert_eq!(
        snapshot.file_identity().decode().expect("item must decode"),
        item_key()
    );
    assert_process_snapshot(&snapshot);
}
