//! Native keys, options, failure classes and hydration request boundaries.
#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use super::*;

#[test]
fn progress_reporter_keeps_only_compact_native_correlation() {
    let request = fetch_request(
        4096,
        WindowsCallbackRange::exact(0, 4096).expect("range should be valid"),
    );
    let info = request.snapshot().info();
    let reporter = request.progress_reporter();
    let correlation = reporter.correlation();

    assert_eq!(correlation.generation(), info.generation());
    assert_eq!(correlation.connection_key(), info.connection_key());
    assert_eq!(correlation.transfer_key(), info.transfer_key());
    assert_eq!(correlation.request_key(), info.request_key());
    assert_eq!(correlation.file_id(), info.file_id());
    assert!(std::mem::size_of_val(&reporter) <= 64);
}

#[cfg(windows)]
#[test]
fn detached_requests_reject_every_native_completion_path_without_calling_cfapi() {
    let request = fetch_request(
        4096,
        WindowsCallbackRange::exact(0, 4096).expect("range should be valid"),
    );
    assert!(matches!(
        request.progress_reporter().report(
            &WindowsFetchDataWaiterRegistry::new(),
            WindowsFetchDataProgress::new(4096, 0).expect("progress should be valid"),
            Instant::now(),
        ),
        Err(WindowsCloudFilesError::MissingNativeCompletionAuthority)
    ));
    assert!(matches!(
        request.fail(WindowsFetchDataFailure::ProviderTerminated),
        Err(WindowsCloudFilesError::MissingNativeCompletionAuthority)
    ));

    let session = WindowsConnectionSession::new(generation(7));
    let request = WindowsCallbackRequest::detached_preflight(
        WindowsPreflightSnapshot::Delete {
            info: info_snapshot(),
            flags: 0,
        },
        session
            .begin_callback(generation(7))
            .expect("preflight fixture should acquire a lease"),
    )
    .expect("detached preflight should construct");
    let WindowsCallbackRequest::Preflight(request) = request else {
        panic!("fixture should create a preflight request");
    };
    assert!(matches!(
        request.approve(),
        Err(WindowsCloudFilesError::MissingNativeCompletionAuthority)
    ));
}

#[test]
fn native_scalar_keys_preserve_the_complete_signed_domain() {
    for value in [i64::MIN, -1, 0, 1, i64::MAX] {
        assert_eq!(WindowsConnectionKey::new(value).get(), value);
        assert_eq!(WindowsTransferKey::new(value).get(), value);
        assert_eq!(WindowsRequestKey::new(value).get(), value);
    }
}

#[test]
fn connect_options_default_to_no_optional_native_behavior() {
    assert_eq!(
        WindowsSyncRootConnectOptions::default(),
        WindowsSyncRootConnectOptions {
            require_process_info: false,
            require_full_file_path: false,
            block_self_implicit_hydration: false,
        }
    );
}

#[test]
fn fetch_failure_classifications_are_explicit_and_non_overlapping() {
    let failures = [
        WindowsFetchDataFailure::InvalidRequest,
        WindowsFetchDataFailure::InsufficientResources,
        WindowsFetchDataFailure::ProviderTerminated,
        WindowsFetchDataFailure::AuthenticationFailed,
        WindowsFetchDataFailure::AccessDenied,
        WindowsFetchDataFailure::NotInSync,
        WindowsFetchDataFailure::NetworkUnavailable,
        WindowsFetchDataFailure::NotSupported,
        WindowsFetchDataFailure::Cancelled,
        WindowsFetchDataFailure::Unsuccessful,
    ];
    for (index, failure) in failures.iter().enumerate() {
        assert!(!failures[..index].contains(failure));
        assert_ne!(format!("{failure:?}"), "");
    }
}

#[test]
fn hydration_request_binds_stable_identity_revision_size_generation_and_alignment() {
    let revision =
        ContentRevision::from_slice(b"revision-7").expect("revision fixture should be non-empty");
    let request = fetch_request(
        8192,
        WindowsCallbackRange::exact(0, 4096).expect("aligned range should be valid"),
    );
    let hydration = request
        .hydration_request(
            revision.clone(),
            Alignment::new(65_536).expect("backend alignment should be non-zero"),
        )
        .expect("valid callback should build hydration request");

    assert_eq!(hydration.session_generation(), generation(7));
    assert_eq!(hydration.alignment().get(), 65_536);
    assert_eq!(hydration.read().key(), &key("namespace", "root", "item"));
    assert_eq!(hydration.read().revision(), &revision);
    assert_eq!(hydration.read().expected_size(), 8192);
    assert_eq!(
        hydration.read().read_range(),
        ContentReadRange::Range(ByteRange::new(0, 4096).expect("range should be valid"))
    );
}

#[test]
fn hydration_request_resolves_cf_eof_and_rejects_every_native_range_boundary() {
    let revision =
        ContentRevision::from_slice(b"revision").expect("revision fixture should be non-empty");
    let eof = fetch_request(
        5000,
        WindowsCallbackRange::to_end(4096).expect("EOF range should be valid"),
    )
    .hydration_request(revision.clone(), Alignment::ONE)
    .expect("aligned EOF tail should build hydration request");
    assert_eq!(eof.alignment().get(), CFAPI_TRANSFER_ALIGNMENT_BYTES);
    assert_eq!(
        eof.read().read_range(),
        ContentReadRange::Range(ByteRange::new(4096, 904).expect("EOF range should be valid"))
    );

    let cases = [
        (
            fetch_request(
                8192,
                WindowsCallbackRange::exact(1, 4096).expect("scalar range should construct"),
            ),
            "CFAPI transfer offset must be aligned to 4096 bytes",
        ),
        (
            fetch_request(
                8192,
                WindowsCallbackRange::exact(0, 1).expect("scalar range should construct"),
            ),
            "CFAPI transfer length must be aligned to 4096 bytes unless it reaches end-of-file",
        ),
        (
            fetch_request(
                4096,
                WindowsCallbackRange::to_end(4096).expect("EOF range should construct"),
            ),
            "CFAPI fetch range resolves to an empty successful transfer",
        ),
        (
            fetch_request(
                4096,
                WindowsCallbackRange::exact(0, 8192).expect("scalar range should construct"),
            ),
            "CFAPI fetch range exceeds callback file size",
        ),
    ];
    for (request, reason) in cases {
        assert!(matches!(
            request.hydration_request(revision.clone(), Alignment::ONE),
            Err(WindowsCloudFilesError::InvalidFetchTransfer {
                reason: actual
            }) if actual == reason
        ));
    }

    let overflow = fetch_request(
        8192,
        WindowsCallbackRange::exact(0, 4096).expect("range should be valid"),
    )
    .hydration_request(
        revision,
        Alignment::new(u64::MAX).expect("maximum alignment should be non-zero"),
    );
    assert!(matches!(
        overflow,
        Err(WindowsCloudFilesError::Core(
            CloudFilesCoreError::AlignmentIntersectionOverflow {
                left: CFAPI_TRANSFER_ALIGNMENT_BYTES,
                right: u64::MAX
            }
        ))
    ));
}

#[test]
fn transfer_requires_exact_revision_offset_length_and_total_size_without_copying_semantics() {
    let revision =
        ContentRevision::from_slice(b"revision").expect("revision fixture should be non-empty");
    let request = fetch_request(
        8192,
        WindowsCallbackRange::exact(0, 4096).expect("range should be valid"),
    );
    let bytes = Bytes::from(vec![0x5a; 4096]);
    let transfer = WindowsFetchDataTransfer::from_response(
        request.snapshot(),
        &revision,
        ContentReadResponse::new(revision.clone(), 0, bytes.clone(), 8192)
            .expect("response fixture should be valid"),
    )
    .expect("exact response should become a transfer");
    assert_eq!(transfer.offset(), 0);
    assert_eq!(transfer.length(), 4096);
    assert_eq!(transfer.bytes(), bytes.as_ref());

    let wrong_revision =
        ContentRevision::from_slice(b"other").expect("revision fixture should be non-empty");
    assert!(matches!(
        WindowsFetchDataTransfer::from_response(
            request.snapshot(),
            &revision,
            ContentReadResponse::new(wrong_revision, 0, Bytes::from(vec![0; 4096]), 8192)
                .expect("response shape should construct")
        ),
        Err(WindowsCloudFilesError::Core(
            CloudFilesCoreError::InvalidContentResponse {
                reason: "response revision does not match the requested revision"
            }
        ))
    ));
    assert!(matches!(
        WindowsFetchDataTransfer::from_response(
            request.snapshot(),
            &revision,
            ContentReadResponse::new(revision.clone(), 4096, Bytes::from(vec![0; 4096]), 8192)
                .expect("response shape should construct")
        ),
        Err(WindowsCloudFilesError::Core(
            CloudFilesCoreError::InvalidContentResponse {
                reason: "range response starts at a different offset"
            }
        ))
    ));
    assert!(matches!(
        WindowsFetchDataTransfer::from_response(
            request.snapshot(),
            &revision,
            ContentReadResponse::new(revision.clone(), 0, Bytes::from(vec![0; 4095]), 8192)
                .expect("response shape should construct")
        ),
        Err(WindowsCloudFilesError::Core(
            CloudFilesCoreError::InvalidContentResponse {
                reason: "range response length does not match the requested extent"
            }
        ))
    ));
    assert!(matches!(
        WindowsFetchDataTransfer::from_response(
            request.snapshot(),
            &revision,
            ContentReadResponse::new(revision.clone(), 0, Bytes::from(vec![0; 4096]), 16_384)
                .expect("response shape should construct")
        ),
        Err(WindowsCloudFilesError::Core(
            CloudFilesCoreError::InvalidContentResponse {
                reason: "response size does not match metadata for the requested revision"
            }
        ))
    ));
}

#[test]
fn hydration_errors_map_to_specific_cfapi_failure_classes() {
    assert_eq!(
        WindowsFetchDataFailure::from_hydration_error(&HydrationError::InFlightLimitExceeded {
            scope: "global",
        }),
        WindowsFetchDataFailure::InsufficientResources
    );
    assert_eq!(
        WindowsFetchDataFailure::from_hydration_error(&HydrationError::Cancelled),
        WindowsFetchDataFailure::Cancelled
    );
    assert_eq!(
        WindowsFetchDataFailure::from_hydration_error(&HydrationError::Contract(
            CloudFilesCoreError::InvalidContentResponse { reason: "fixture" }
        )),
        WindowsFetchDataFailure::InvalidRequest
    );

    let cases = [
        (
            CloudBackendErrorKind::NotFound,
            WindowsFetchDataFailure::NotInSync,
        ),
        (
            CloudBackendErrorKind::AuthenticationRequired,
            WindowsFetchDataFailure::AuthenticationFailed,
        ),
        (
            CloudBackendErrorKind::PermissionDenied,
            WindowsFetchDataFailure::AccessDenied,
        ),
        (
            CloudBackendErrorKind::Conflict,
            WindowsFetchDataFailure::NotInSync,
        ),
        (
            CloudBackendErrorKind::PreconditionFailed,
            WindowsFetchDataFailure::NotInSync,
        ),
        (
            CloudBackendErrorKind::InvalidRequest,
            WindowsFetchDataFailure::InvalidRequest,
        ),
        (
            CloudBackendErrorKind::RateLimited,
            WindowsFetchDataFailure::NetworkUnavailable,
        ),
        (
            CloudBackendErrorKind::TemporarilyUnavailable,
            WindowsFetchDataFailure::NetworkUnavailable,
        ),
        (
            CloudBackendErrorKind::Unsupported,
            WindowsFetchDataFailure::NotSupported,
        ),
        (
            CloudBackendErrorKind::InvalidResponse,
            WindowsFetchDataFailure::Unsuccessful,
        ),
        (
            CloudBackendErrorKind::Internal,
            WindowsFetchDataFailure::Unsuccessful,
        ),
    ];
    for (kind, expected) in cases {
        let error = HydrationError::Backend(CloudBackendError::new(kind));
        assert_eq!(
            WindowsFetchDataFailure::from_hydration_error(&error),
            expected
        );
    }
}
