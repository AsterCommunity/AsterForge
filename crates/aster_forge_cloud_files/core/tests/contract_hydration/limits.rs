//! Work identity, work limits, backend failures and work cleanup.

use super::*;

#[tokio::test]
async fn same_item_revision_and_session_with_different_expected_sizes_do_not_share() {
    let (fixture, content) = content_fixture();
    let backend = Arc::new(RecordingContentBackend::new(vec![content.clone()]));
    let coordinator =
        HydrationCoordinator::new(Arc::clone(&backend) as Arc<dyn CloudContentBackend>);
    let normal = coordinator
        .request(request(
            &fixture,
            content.revision.clone(),
            0,
            4,
            1,
            generation(1),
        ))
        .expect("normal waiter should register");
    let wrong_size = coordinator
        .request(HydrationRequest::range(
            fixture.moved_file().key().clone(),
            content.revision,
            15,
            range(0, 4),
            Alignment::ONE,
            generation(1),
        ))
        .expect("different-size waiter should register");
    let (normal, wrong_size) = tokio::join!(normal.wait(), wrong_size.wait());
    assert!(normal.is_ok());
    assert!(matches!(wrong_size, Err(HydrationError::Contract(_))));
    assert_eq!(backend.requests().len(), 2);
}

#[tokio::test]
async fn different_physical_alignments_do_not_share_work() {
    let (fixture, content) = content_fixture();
    let backend = Arc::new(RecordingContentBackend::new(vec![content.clone()]));
    let coordinator =
        HydrationCoordinator::new(Arc::clone(&backend) as Arc<dyn CloudContentBackend>);
    let first = coordinator
        .request(request(
            &fixture,
            content.revision.clone(),
            3,
            3,
            4,
            generation(1),
        ))
        .expect("first aligned waiter should register");
    let second = coordinator
        .request(request(&fixture, content.revision, 3, 3, 8, generation(1)))
        .expect("second aligned waiter should register");
    let (first, second) = tokio::join!(first.wait(), second.wait());
    assert!(first.is_ok());
    assert!(second.is_ok());
    assert_eq!(backend.requests().len(), 2);
}

#[tokio::test]
async fn coordinator_enforces_global_and_per_content_work_limits() {
    let (fixture, content) = content_fixture();
    let revision = content.revision.clone();
    let backend = Arc::new(RecordingContentBackend::new(vec![content.clone()]));
    let coordinator = HydrationCoordinator::with_limits(
        Arc::clone(&backend) as Arc<dyn CloudContentBackend>,
        HydrationLimits {
            max_in_flight_work: 1,
            max_in_flight_per_content: 1,
        },
    );
    let first = coordinator
        .request(request(&fixture, revision.clone(), 0, 2, 1, generation(1)))
        .expect("first work should fit the limit");
    let second = coordinator.request(request(&fixture, revision.clone(), 4, 2, 1, generation(1)));
    assert!(matches!(
        second,
        Err(HydrationError::InFlightLimitExceeded { scope: "global" })
    ));
    first
        .wait()
        .await
        .expect("first work should complete and release capacity");
    coordinator
        .request(request(&fixture, revision, 4, 2, 1, generation(1)))
        .expect("capacity should be released after completion");

    let zero_global = HydrationCoordinator::with_limits(
        Arc::clone(&backend) as Arc<dyn CloudContentBackend>,
        HydrationLimits {
            max_in_flight_work: 0,
            max_in_flight_per_content: 1,
        },
    );
    assert!(matches!(
        zero_global.request(request(
            &fixture,
            content.revision.clone(),
            0,
            1,
            1,
            generation(2),
        )),
        Err(HydrationError::InFlightLimitExceeded { scope: "global" })
    ));

    let zero_content = HydrationCoordinator::with_limits(
        backend as Arc<dyn CloudContentBackend>,
        HydrationLimits {
            max_in_flight_work: 1,
            max_in_flight_per_content: 0,
        },
    );
    assert!(matches!(
        zero_content.request(request(&fixture, content.revision, 0, 1, 1, generation(3),)),
        Err(HydrationError::InFlightLimitExceeded { scope: "content" })
    ));
}

#[tokio::test]
async fn shared_backend_error_is_delivered_to_every_waiter_with_one_backend_call() {
    let (fixture, content) = content_fixture();
    let backend = Arc::new(FailingContentBackend::new(CloudBackendError::retryable(
        CloudBackendErrorKind::TemporarilyUnavailable,
    )));
    let coordinator =
        HydrationCoordinator::new(Arc::clone(&backend) as Arc<dyn CloudContentBackend>);
    let request = request(&fixture, content.revision, 0, 4, 1, generation(1));
    let first = coordinator
        .request(request.clone())
        .expect("first waiter should register");
    let second = coordinator
        .request(request)
        .expect("second waiter should register");
    let (first, second) = tokio::join!(first.wait(), second.wait());
    for result in [first, second] {
        assert!(matches!(
            result,
            Err(HydrationError::Backend(error))
                if error.kind() == CloudBackendErrorKind::TemporarilyUnavailable
        ));
    }
    assert_eq!(backend.requests(), 1);
}

#[tokio::test]
async fn backend_response_contract_rejects_wrong_offset_size_and_range_length() {
    let (fixture, content) = content_fixture();
    for fault in [
        ResponseFault::WrongOffset,
        ResponseFault::WrongTotalSize,
        ResponseFault::ShortRange,
        ResponseFault::LongRange,
    ] {
        let backend = Arc::new(FaultyContentBackend { fault });
        let coordinator = HydrationCoordinator::new(backend as Arc<dyn CloudContentBackend>);
        let waiter = coordinator
            .request(request(
                &fixture,
                content.revision.clone(),
                2,
                4,
                1,
                generation(1),
            ))
            .expect("waiter should register");
        assert!(matches!(
            waiter.wait().await,
            Err(HydrationError::Contract(_))
        ));
    }

    let backend = Arc::new(FaultyContentBackend {
        fault: ResponseFault::ShortWhole,
    });
    let coordinator = HydrationCoordinator::new(backend as Arc<dyn CloudContentBackend>);
    let waiter = coordinator
        .request(HydrationRequest::whole(
            fixture.moved_file().key().clone(),
            content.revision,
            16,
            generation(1),
        ))
        .expect("whole waiter should register");
    assert!(matches!(
        waiter.wait().await,
        Err(HydrationError::Contract(_))
    ));
}
