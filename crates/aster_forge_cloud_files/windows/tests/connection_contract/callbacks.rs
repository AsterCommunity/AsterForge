//! Callback notifications, ranges, flags and owned callback info.

use super::*;

#[test]
fn preflight_and_completed_notifications_keep_owned_paths_and_generation_leases() {
    let session = WindowsConnectionSession::new(generation(7));
    let preflight = WindowsCallbackRequest::detached_preflight(
        WindowsPreflightSnapshot::Rename {
            info: info_snapshot(),
            flags: u32::MAX,
            target_path: Some(PathBuf::from(r"\renamed.txt")),
        },
        session
            .begin_callback(generation(7))
            .expect("preflight fixture should acquire a lease"),
    )
    .expect("preflight fixture should bind generation");
    assert_eq!(preflight.generation(), generation(7));
    let WindowsCallbackRequest::Preflight(preflight) = preflight else {
        panic!("fixture should create a preflight request");
    };
    assert!(matches!(
        preflight.snapshot(),
        WindowsPreflightSnapshot::Rename {
            flags: u32::MAX,
            target_path: Some(path),
            ..
        } if path == &PathBuf::from(r"\renamed.txt")
    ));

    let observation = WindowsCallbackRequest::observation(
        WindowsObservedNotification::RenameCompleted {
            info: info_snapshot(),
            flags: 0x8000_0000,
            source_path: Some(PathBuf::from(r"\old.txt")),
        },
        session
            .begin_callback(generation(7))
            .expect("observation fixture should acquire a lease"),
    )
    .expect("observation fixture should bind generation");
    assert!(matches!(
        observation,
        WindowsCallbackRequest::Observation {
            notification: WindowsObservedNotification::RenameCompleted {
                flags: 0x8000_0000,
                source_path: Some(path),
                ..
            },
            ..
        } if path == std::path::Path::new(r"\old.txt")
    ));
}

#[test]
fn callback_ranges_cover_exact_eof_and_all_invalid_boundaries() {
    let signed_max = i64::MAX as u64;
    let exact = WindowsCallbackRange::exact(signed_max - 4, 4)
        .expect("range ending at i64::MAX should be valid");
    assert_eq!(exact.offset(), signed_max - 4);
    assert_eq!(exact.length(), WindowsCallbackRangeLength::Exact(4));
    assert_eq!(exact.end_exclusive(), Some(signed_max));

    let to_end =
        WindowsCallbackRange::from_cfapi(i64::MAX, -1).expect("CF_EOF should be preserved");
    assert_eq!(to_end.offset(), i64::MAX as u64);
    assert_eq!(to_end.length(), WindowsCallbackRangeLength::ToEnd);
    assert_eq!(to_end.end_exclusive(), None);

    assert!(matches!(
        WindowsCallbackRange::exact(0, 0),
        Err(WindowsCloudFilesError::InvalidCallbackSnapshot {
            reason: "callback range length must be non-zero"
        })
    ));
    assert!(matches!(
        WindowsCallbackRange::exact(signed_max, 1),
        Err(WindowsCloudFilesError::InvalidCallbackSnapshot {
            reason: "callback range end exceeds signed CFAPI boundary"
        })
    ));
    assert!(matches!(
        WindowsCallbackRange::exact(signed_max + 1, 1),
        Err(WindowsCloudFilesError::InvalidCallbackSnapshot {
            reason: "callback range offset exceeds signed CFAPI boundary"
        })
    ));
    assert!(matches!(
        WindowsCallbackRange::exact(0, signed_max + 1),
        Err(WindowsCloudFilesError::InvalidCallbackSnapshot {
            reason: "callback range length exceeds signed CFAPI boundary"
        })
    ));
    assert!(matches!(
        WindowsCallbackRange::to_end(signed_max + 1),
        Err(WindowsCloudFilesError::InvalidCallbackSnapshot {
            reason: "callback range offset exceeds signed CFAPI boundary"
        })
    ));
    assert!(matches!(
        WindowsCallbackRange::from_cfapi(-1, 1),
        Err(WindowsCloudFilesError::InvalidCallbackSnapshot {
            reason: "callback range offset must be non-negative"
        })
    ));
    for length in [i64::MIN, -2, 0] {
        assert!(matches!(
            WindowsCallbackRange::from_cfapi(0, length),
            Err(WindowsCloudFilesError::InvalidCallbackSnapshot {
                reason: "callback range length must be positive or CF_EOF"
            })
        ));
    }
}

#[test]
fn callback_flag_bitsets_preserve_known_and_future_bits() {
    let fetch = WindowsFetchDataFlags::from_bits_retain(0x8000_0003);
    assert_eq!(fetch.bits(), 0x8000_0003);
    assert!(fetch.contains(WindowsFetchDataFlags::RECOVERY));
    assert!(fetch.contains(WindowsFetchDataFlags::EXPLICIT_HYDRATION));

    let cancel = WindowsCancelFetchDataFlags::from_bits_retain(0x4000_0003);
    assert_eq!(cancel.bits(), 0x4000_0003);
    assert!(cancel.contains(WindowsCancelFetchDataFlags::IO_TIMEOUT));
    assert!(cancel.contains(WindowsCancelFetchDataFlags::IO_ABORTED));
}

#[test]
fn recovery_flag_and_restart_replacement_preserve_explicit_native_state() {
    let snapshot = WindowsFetchDataSnapshot::new(
        info_snapshot_with_size(4096),
        WindowsFetchDataFlags::RECOVERY,
        WindowsCallbackRange::exact(0, 4096).expect("range fixture should be valid"),
        None,
        0,
        0,
    );
    assert!(snapshot.is_recovery());

    let item = aster_forge_cloud_files_core::CloudItem::file(
        key("namespace", "root", "item"),
        CloudItemId::new("root-item").expect("parent fixture should be valid"),
        "recovered.bin",
        aster_forge_cloud_files_core::MetadataRevision::from_slice(b"metadata-v2")
            .expect("metadata revision should be valid"),
        aster_forge_cloud_files_core::CloudContentMetadata::new(
            ContentRevision::from_slice(b"content-v2").expect("content revision should be valid"),
            None,
            4096,
        ),
    )
    .expect("item fixture should be valid");
    let metadata = aster_forge_cloud_files_windows::WindowsPlaceholderMetadata::from_item(
        &item,
        aster_forge_cloud_files_windows::WindowsFileTimes::default(),
    )
    .expect("replacement metadata should be valid");
    let identity = WindowsFileIdentity::encode(item.key()).expect("identity should encode");
    let restart = WindowsRestartHydration::new()
        .with_metadata(metadata)
        .with_identity(identity.clone())
        .mark_in_sync();
    assert_eq!(restart.metadata(), Some(metadata));
    assert_eq!(restart.identity(), Some(&identity));
    assert!(restart.should_mark_in_sync());
}

#[test]
fn callback_info_owns_every_pointer_backed_value_and_exposes_exact_scalars() {
    let info = info_snapshot();
    assert_eq!(info.generation(), generation(7));
    assert_eq!(info.connection_key().get(), i64::MIN);
    assert_eq!(info.transfer_key().get(), -42);
    assert_eq!(info.request_key().get(), i64::MAX);
    assert_eq!(
        info.volume_guid_name(),
        Some(std::ffi::OsStr::new(r"\\?\Volume{fixture}"))
    );
    assert_eq!(info.volume_dos_name(), Some(std::ffi::OsStr::new("X:")));
    assert_eq!(info.volume_serial_number(), u32::MAX);
    assert_eq!(info.sync_root_file_id(), -17);
    assert_eq!(
        info.sync_root_identity()
            .decode()
            .expect("scope should decode"),
        scope("namespace", "root")
    );
    assert_eq!(info.file_id(), i64::MAX);
    assert_eq!(info.file_size(), i64::MAX as u64);
    assert_eq!(
        info.file_identity().decode().expect("item should decode"),
        key("namespace", "root", "item")
    );
    assert_eq!(
        info.normalized_path(),
        Some(std::path::Path::new(r"\folder\file.txt"))
    );
    assert_eq!(info.priority_hint(), CFAPI_MAX_PRIORITY_HINT);

    let process = info.process().expect("process snapshot should be present");
    assert_eq!(process.process_id, u32::MAX);
    assert_eq!(
        process.image_path.as_deref(),
        Some(std::path::Path::new(r"C:\fixture.exe"))
    );
    assert_eq!(
        process.package_name.as_deref(),
        Some(std::ffi::OsStr::new("package"))
    );
    assert_eq!(
        process.application_id.as_deref(),
        Some(std::ffi::OsStr::new("application"))
    );
    assert_eq!(
        process.command_line.as_deref(),
        Some(std::ffi::OsStr::new("fixture.exe --test"))
    );
    assert_eq!(process.session_id, u32::MAX);

    let debug = format!("{info:?}");
    assert!(!debug.contains("namespace"));
    assert!(!debug.contains("item"));
    assert!(!debug.contains("fixture.exe"));
    assert!(!debug.contains("folder"));
}

#[test]
fn callback_info_rejects_priority_size_and_cross_scope_identity() {
    let make = |file_size, priority, file_identity| {
        WindowsCallbackInfoSnapshot::new(
            generation(1),
            WindowsConnectionKey::new(1),
            WindowsTransferKey::new(2),
            WindowsRequestKey::new(3),
            None,
            None,
            0,
            4,
            WindowsSyncRootIdentity::encode(&scope("namespace", "root"))
                .expect("sync root should encode"),
            5,
            file_size,
            file_identity,
            None,
            priority,
            None,
        )
    };

    let matching = WindowsFileIdentity::encode(&key("namespace", "root", "item"))
        .expect("matching identity should encode");
    assert!(matches!(
        make(0, CFAPI_MAX_PRIORITY_HINT + 1, matching.clone()),
        Err(WindowsCloudFilesError::InvalidCallbackSnapshot {
            reason: "priority hint exceeds CFAPI maximum"
        })
    ));
    assert!(matches!(
        make(i64::MAX as u64 + 1, 0, matching),
        Err(WindowsCloudFilesError::InvalidCallbackSnapshot {
            reason: "callback file size exceeds signed CFAPI boundary"
        })
    ));
    assert!(matches!(
        make(
            0,
            0,
            WindowsFileIdentity::encode(&key("namespace", "other-root", "item"))
                .expect("cross-scope identity should encode")
        ),
        Err(WindowsCloudFilesError::InvalidCallbackSnapshot {
            reason: "file identity belongs to another sync-root scope"
        })
    ));
}

#[test]
fn fetch_and_cancel_snapshots_preserve_all_callback_specific_fields() {
    let required = WindowsCallbackRange::exact(4, 8).expect("required range should be valid");
    let optional = WindowsCallbackRange::to_end(0).expect("to-end range should be valid");
    let fetch = WindowsFetchDataSnapshot::new(
        info_snapshot(),
        WindowsFetchDataFlags::from_bits_retain(0x83),
        required,
        Some(optional),
        i64::MIN,
        u32::MAX,
    );
    assert_eq!(fetch.info().generation(), generation(7));
    assert_eq!(fetch.flags().bits(), 0x83);
    assert_eq!(fetch.required_range(), required);
    assert_eq!(fetch.optional_range(), Some(optional));
    assert_eq!(fetch.last_dehydration_time(), i64::MIN);
    assert_eq!(fetch.last_dehydration_reason(), u32::MAX);

    let cancel = WindowsCancelFetchDataSnapshot::new(
        info_snapshot(),
        WindowsCancelFetchDataFlags::from_bits_retain(0x43),
        required,
    );
    assert_eq!(cancel.info().generation(), generation(7));
    assert_eq!(cancel.flags().bits(), 0x43);
    assert_eq!(cancel.range(), required);
}
