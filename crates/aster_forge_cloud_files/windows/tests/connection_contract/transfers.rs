//! Transfers, cancellation and the watchdog.
#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use super::*;

#[tokio::test]
async fn prepare_transfer_drives_coordinator_and_keeps_terminal_ownership_with_request() {
    let backend = Arc::new(RecordingContentBackend::successful());
    let coordinator = HydrationCoordinator::new(backend.clone() as Arc<dyn CloudContentBackend>);
    let revision =
        ContentRevision::from_slice(b"revision").expect("revision fixture should be non-empty");
    let request = fetch_request(
        8192,
        WindowsCallbackRange::exact(0, 4096).expect("range should be valid"),
    );

    let transfer = request
        .prepare_transfer(&coordinator, revision.clone(), Alignment::ONE)
        .await
        .expect("coordinator result should prepare a native transfer");
    assert_eq!(transfer.offset(), 0);
    assert_eq!(transfer.length(), 4096);
    assert_eq!(transfer.bytes(), vec![0x5a; 4096]);
    assert!(!request.terminal_attempted());

    let requests = backend.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].key(), &key("namespace", "root", "item"));
    assert_eq!(requests[0].revision(), &revision);
    assert_eq!(requests[0].expected_size(), 8192);
    assert_eq!(
        requests[0].read_range(),
        ContentReadRange::Range(ByteRange::new(0, 4096).expect("range should be valid"))
    );
}

#[tokio::test]
async fn prepare_transfer_preserves_backend_failure_and_does_not_consume_terminal_gate() {
    let backend_error = CloudBackendError::retryable(CloudBackendErrorKind::TemporarilyUnavailable);
    let backend = Arc::new(RecordingContentBackend::failing(backend_error.clone()));
    let coordinator = HydrationCoordinator::new(backend as Arc<dyn CloudContentBackend>);
    let request = fetch_request(
        8192,
        WindowsCallbackRange::exact(0, 4096).expect("range should be valid"),
    );
    let result = request
        .prepare_transfer(
            &coordinator,
            ContentRevision::from_slice(b"revision").expect("revision fixture should be non-empty"),
            Alignment::ONE,
        )
        .await;

    assert!(matches!(
        result,
        Err(WindowsCloudFilesError::Hydration(HydrationError::Backend(error)))
            if error == backend_error
    ));
    assert!(!request.terminal_attempted());
}

#[tokio::test]
async fn registered_transfer_full_cancel_wakes_waiter_without_native_completion() {
    let backend = Arc::new(BlockingContentBackend::new());
    let coordinator = HydrationCoordinator::new(backend.clone() as Arc<dyn CloudContentBackend>);
    let registry = WindowsFetchDataWaiterRegistry::new();
    let mut request = fetch_request(
        8192,
        WindowsCallbackRange::exact(0, 4096).expect("range should be valid"),
    );
    let cancel = WindowsCancelFetchDataSnapshot::new(
        info_snapshot(),
        WindowsCancelFetchDataFlags::IO_ABORTED,
        WindowsCallbackRange::exact(0, 4096).expect("cancel range should be valid"),
    );
    let revision =
        ContentRevision::from_slice(b"revision").expect("revision fixture should be non-empty");
    let task = tokio::spawn({
        let coordinator = coordinator.clone();
        let registry = registry.clone();
        async move {
            let result = request
                .prepare_registered_transfer(&coordinator, revision, Alignment::ONE, &registry)
                .await;
            (request, result)
        }
    });
    for _ in 0..100 {
        if registry.metrics().active_waiters() == 1 {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(registry.metrics().active_waiters(), 1);

    let outcome = registry
        .cancel(&cancel)
        .expect("matching cancellation should validate");
    assert_eq!(outcome.fully_matched(), 1);
    assert_eq!(outcome.cancelled(), 1);
    assert_eq!(outcome.partially_matched(), 0);
    let repeated = registry
        .cancel(&cancel)
        .expect("repeated cancellation should validate");
    assert_eq!(repeated.already_cancelled(), 1);
    let (mut request, result) = task.await.expect("hydration task should join");
    assert!(matches!(result, Ok(WindowsFetchDataPreparation::Cancelled)));
    assert!(matches!(
        request
            .prepare_registered_transfer(
                &coordinator,
                ContentRevision::from_slice(b"replacement")
                    .expect("revision fixture should be non-empty"),
                Alignment::ONE,
                &registry,
            )
            .await,
        Ok(WindowsFetchDataPreparation::Cancelled)
    ));
    assert_eq!(registry.metrics().active_waiters(), 0);
    assert_eq!(registry.metrics().registered_waiters(), 1);
    assert_eq!(registry.metrics().cancelled_waiters(), 1);
    assert_eq!(registry.metrics().already_cancelled_waiters(), 1);
    assert!(backend.requests().len() <= 1);
}

#[tokio::test]
async fn registered_transfer_partial_cancel_retains_bytes_outside_cancel_range() {
    let backend = Arc::new(BlockingContentBackend::new());
    let coordinator = HydrationCoordinator::new(backend.clone() as Arc<dyn CloudContentBackend>);
    let registry = WindowsFetchDataWaiterRegistry::new();
    let mut request = fetch_request(
        8192,
        WindowsCallbackRange::exact(0, 8192).expect("range should be valid"),
    );
    let cancel = WindowsCancelFetchDataSnapshot::new(
        info_snapshot(),
        WindowsCancelFetchDataFlags::IO_TIMEOUT,
        WindowsCallbackRange::exact(0, 4096).expect("cancel range should be valid"),
    );
    let revision =
        ContentRevision::from_slice(b"revision").expect("revision fixture should be non-empty");
    let task = tokio::spawn({
        let registry = registry.clone();
        async move {
            request
                .prepare_registered_transfer(&coordinator, revision, Alignment::ONE, &registry)
                .await
        }
    });
    for _ in 0..100 {
        if registry.metrics().active_waiters() == 1 {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(registry.metrics().active_waiters(), 1);

    let outcome = registry
        .cancel(&cancel)
        .expect("partial cancellation should validate");
    assert_eq!(outcome.fully_matched(), 0);
    assert_eq!(outcome.partially_matched(), 1);
    assert_eq!(outcome.cancelled(), 0);
    assert_eq!(registry.metrics().active_waiters(), 1);

    backend.release();
    let preparation = task
        .await
        .expect("hydration task should join")
        .expect("retained waiter should complete");
    let WindowsFetchDataPreparation::Transfer(preparation) = preparation else {
        panic!("partial cancellation must retain a transfer");
    };
    assert_eq!(preparation.length(), 8192);
    assert_eq!(registry.metrics().active_waiters(), 0);
    assert_eq!(registry.metrics().partially_matched_waiters(), 1);
}

#[tokio::test]
async fn cancellation_correlation_includes_session_generation() {
    let backend = Arc::new(BlockingContentBackend::new());
    let coordinator = HydrationCoordinator::new(backend.clone() as Arc<dyn CloudContentBackend>);
    let registry = WindowsFetchDataWaiterRegistry::new();
    let mut request = fetch_request(
        8192,
        WindowsCallbackRange::exact(0, 4096).expect("range should be valid"),
    );
    let cancel = WindowsCancelFetchDataSnapshot::new(
        info_snapshot_with_generation(generation(8)),
        WindowsCancelFetchDataFlags::IO_ABORTED,
        WindowsCallbackRange::exact(0, 4096).expect("cancel range should be valid"),
    );
    let revision =
        ContentRevision::from_slice(b"revision").expect("revision fixture should be non-empty");
    let task = tokio::spawn({
        let registry = registry.clone();
        async move {
            request
                .prepare_registered_transfer(&coordinator, revision, Alignment::ONE, &registry)
                .await
        }
    });
    for _ in 0..100 {
        if registry.metrics().active_waiters() == 1 {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(
        registry.cancel(&cancel).expect("range should validate"),
        WindowsFetchDataCancellationOutcome::default()
    );
    assert_eq!(registry.metrics().unmatched_cancellations(), 1);
    backend.release();
    assert!(matches!(
        task.await.expect("hydration task should join"),
        Ok(WindowsFetchDataPreparation::Transfer(_))
    ));
}

#[tokio::test]
async fn subset_cancel_only_releases_fully_covered_waiters_with_same_correlation() {
    let backend = Arc::new(BlockingContentBackend::new());
    let coordinator = HydrationCoordinator::new(backend.clone() as Arc<dyn CloudContentBackend>);
    let registry = WindowsFetchDataWaiterRegistry::new();
    let mut first = fetch_request(
        8192,
        WindowsCallbackRange::exact(0, 4096).expect("first range should be valid"),
    );
    let mut second = fetch_request(
        8192,
        WindowsCallbackRange::exact(4096, 4096).expect("second range should be valid"),
    );
    let revision =
        ContentRevision::from_slice(b"revision").expect("revision fixture should be non-empty");
    let first_task = tokio::spawn({
        let coordinator = coordinator.clone();
        let registry = registry.clone();
        let revision = revision.clone();
        async move {
            first
                .prepare_registered_transfer(&coordinator, revision, Alignment::ONE, &registry)
                .await
        }
    });
    let second_task = tokio::spawn({
        let registry = registry.clone();
        async move {
            second
                .prepare_registered_transfer(&coordinator, revision, Alignment::ONE, &registry)
                .await
        }
    });
    for _ in 0..100 {
        if registry.metrics().active_waiters() == 2 && backend.requests().len() == 2 {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(registry.metrics().active_waiters(), 2);
    assert_eq!(backend.requests().len(), 2);

    let cancel = WindowsCancelFetchDataSnapshot::new(
        info_snapshot(),
        WindowsCancelFetchDataFlags::IO_ABORTED,
        WindowsCallbackRange::exact(0, 4096).expect("cancel range should be valid"),
    );
    let outcome = registry
        .cancel(&cancel)
        .expect("subset cancellation should validate");
    assert_eq!(outcome.fully_matched(), 1);
    assert_eq!(outcome.partially_matched(), 0);
    assert_eq!(outcome.cancelled(), 1);

    backend.release();
    assert!(matches!(
        first_task.await.expect("first hydration task should join"),
        Ok(WindowsFetchDataPreparation::Cancelled)
    ));
    assert!(matches!(
        second_task
            .await
            .expect("second hydration task should join"),
        Ok(WindowsFetchDataPreparation::Transfer(_))
    ));
    assert_eq!(registry.metrics().active_waiters(), 0);
    assert_eq!(registry.metrics().registered_waiters(), 2);
    assert_eq!(registry.metrics().fully_matched_waiters(), 1);
}

#[tokio::test]
async fn watchdog_timeout_is_distinct_from_platform_cancellation_and_does_not_reregister() {
    let backend = Arc::new(BlockingContentBackend::new());
    let coordinator = HydrationCoordinator::new(backend.clone() as Arc<dyn CloudContentBackend>);
    let config = WindowsFetchDataWatchdogConfig::new(Duration::from_secs(1))
        .expect("watchdog fixture should be valid");
    let registry = WindowsFetchDataWaiterRegistry::with_watchdog_config(config);
    let mut request = fetch_request(
        4096,
        WindowsCallbackRange::exact(0, 4096).expect("range should be valid"),
    );
    let revision =
        ContentRevision::from_slice(b"revision").expect("revision fixture should be non-empty");
    let started = Instant::now();
    let task = tokio::spawn({
        let coordinator = coordinator.clone();
        let registry = registry.clone();
        let revision = revision.clone();
        async move {
            request
                .prepare_registered_transfer(
                    &coordinator,
                    revision.clone(),
                    Alignment::ONE,
                    &registry,
                )
                .await
                .map(|outcome| (request, revision, outcome))
        }
    });
    for _ in 0..100 {
        if registry.metrics().active_waiters() == 1 {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(registry.metrics().active_waiters(), 1);
    assert_eq!(
        registry
            .report_progress(
                &info_snapshot_with_size(4096),
                WindowsFetchDataProgress::new(4096, 1024)
                    .expect("progress fixture should be valid"),
                started + Duration::from_millis(500),
            )
            .expect("progress should refresh the matching waiter"),
        1
    );
    assert_eq!(
        registry
            .poll_watchdog(started + Duration::from_secs(1))
            .cancelled(),
        0
    );
    assert_eq!(
        registry
            .poll_watchdog(started + Duration::from_secs(2))
            .cancelled(),
        1
    );
    let (mut request, revision, outcome) = task
        .await
        .expect("watchdog task should join")
        .expect("watchdog preparation should return a typed outcome");
    assert!(matches!(outcome, WindowsFetchDataPreparation::TimedOut));
    assert!(matches!(
        request
            .prepare_registered_transfer(&coordinator, revision, Alignment::ONE, &registry)
            .await,
        Ok(WindowsFetchDataPreparation::TimedOut)
    ));
    assert_eq!(registry.metrics().registered_waiters(), 1);
    assert_eq!(registry.metrics().watchdog_timeouts(), 1);
    assert_eq!(registry.metrics().progress_callbacks(), 1);
    assert_eq!(registry.metrics().progress_updates(), 1);
}

#[test]
fn cancellation_registry_rejects_empty_eof_and_beyond_file_ranges() {
    let registry = WindowsFetchDataWaiterRegistry::new();
    let cases = [
        (
            WindowsCancelFetchDataSnapshot::new(
                info_snapshot_with_size(4096),
                WindowsCancelFetchDataFlags::default(),
                WindowsCallbackRange::to_end(4096).expect("EOF range should construct"),
            ),
            "cancellation range must not be empty",
        ),
        (
            WindowsCancelFetchDataSnapshot::new(
                info_snapshot_with_size(4096),
                WindowsCancelFetchDataFlags::default(),
                WindowsCallbackRange::to_end(8192).expect("EOF range should construct"),
            ),
            "cancellation range offset exceeds callback file size",
        ),
        (
            WindowsCancelFetchDataSnapshot::new(
                info_snapshot_with_size(4096),
                WindowsCancelFetchDataFlags::default(),
                WindowsCallbackRange::exact(0, 8192).expect("range should construct"),
            ),
            "cancellation range exceeds callback file size",
        ),
    ];
    for (snapshot, reason) in cases {
        assert!(matches!(
            registry.cancel(&snapshot),
            Err(WindowsCloudFilesError::InvalidCallbackSnapshot { reason: actual })
                if actual == reason
        ));
    }
    assert_eq!(registry.metrics().cancellation_callbacks(), 0);
}

#[test]
fn cancel_request_snapshot_can_be_inspected_without_reapplying_native_cancellation() {
    let session = WindowsConnectionSession::new(generation(7));
    let lease = session
        .begin_callback(generation(7))
        .expect("cancellation fixture should acquire a lease");
    let request = WindowsCallbackRequest::cancel_fetch_data(
        WindowsCancelFetchDataSnapshot::new(
            info_snapshot(),
            WindowsCancelFetchDataFlags::IO_TIMEOUT,
            WindowsCallbackRange::exact(0, 4096).expect("range should be valid"),
        ),
        lease,
    )
    .expect("cancellation fixture should construct");
    let WindowsCallbackRequest::CancelFetchData(request) = request else {
        panic!("fixture should create a cancellation request");
    };
    let registry = WindowsFetchDataWaiterRegistry::new();
    let outcome = registry
        .cancel(request.snapshot())
        .expect("empty registry cancellation should still validate");
    assert!(!outcome.matched());
    assert_eq!(outcome.fully_matched(), 0);
    assert_eq!(outcome.partially_matched(), 0);
    assert_eq!(outcome.cancelled(), 0);
    assert_eq!(outcome.already_cancelled(), 0);
    assert_eq!(outcome.already_completed(), 0);
    assert_eq!(registry.metrics().cancellation_callbacks(), 1);
    assert_eq!(registry.metrics().unmatched_cancellations(), 1);
    assert_eq!(registry.metrics().fully_matched_waiters(), 0);
    assert_eq!(registry.metrics().partially_matched_waiters(), 0);
    assert_eq!(registry.metrics().cancelled_waiters(), 0);
    assert_eq!(registry.metrics().already_cancelled_waiters(), 0);
    assert_eq!(registry.metrics().completion_races(), 0);
    assert!(format!("{registry:?}").contains("active_waiters"));
}
