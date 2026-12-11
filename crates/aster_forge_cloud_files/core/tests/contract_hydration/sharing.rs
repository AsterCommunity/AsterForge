//! Shared hydration work: concurrent waiters, overlapping ranges and work identity.
#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use super::*;

#[test]
fn hydration_request_constructors_and_accessors_preserve_all_boundaries() {
    let (fixture, content) = content_fixture();
    let whole = HydrationRequest::whole(
        fixture.moved_file().key().clone(),
        content.revision.clone(),
        16,
        generation(3),
    );
    assert_eq!(whole.read().read_range(), ContentReadRange::Whole);
    assert_eq!(whole.alignment(), Alignment::ONE);
    assert_eq!(whole.session_generation(), generation(3));
    assert_eq!(
        HydrationCoordinator::new(Arc::new(FailingContentBackend::new(
            CloudBackendError::new(CloudBackendErrorKind::Internal),
        )))
        .limits(),
        HydrationLimits::DEFAULT
    );

    let range_request = HydrationRequest::new(
        ContentReadRequest::range(
            fixture.moved_file().key().clone(),
            content.revision,
            16,
            range(2, 4),
        ),
        Alignment::new(8).expect("alignment fixture should be valid"),
        generation(4),
    );
    assert_eq!(
        range_request.read().read_range(),
        ContentReadRange::Range(range(2, 4))
    );
    assert_eq!(range_request.alignment().get(), 8);
    assert_eq!(range_request.session_generation(), generation(4));
}

#[tokio::test]
async fn identical_concurrent_waiters_share_one_backend_read() {
    let (fixture, content) = content_fixture();
    let backend = Arc::new(RecordingContentBackend::new(vec![content.clone()]));
    let coordinator =
        HydrationCoordinator::new(Arc::clone(&backend) as Arc<dyn CloudContentBackend>);
    let request = request(&fixture, content.revision, 2, 6, 1, generation(1));

    let first = coordinator
        .request(request.clone())
        .expect("first waiter registration should succeed");
    let second = coordinator
        .request(request)
        .expect("second waiter registration should succeed");
    let (first, second) = tokio::join!(first.wait(), second.wait());

    assert_eq!(
        first
            .expect("first hydration should succeed")
            .bytes()
            .as_ref(),
        b"234567"
    );
    assert_eq!(
        second
            .expect("second hydration should succeed")
            .bytes()
            .as_ref(),
        b"234567"
    );
    assert_eq!(backend.requests().len(), 1);
}

#[tokio::test]
async fn whole_file_waiters_share_one_whole_backend_read() {
    let (fixture, content) = content_fixture();
    let backend = Arc::new(RecordingContentBackend::new(vec![content.clone()]));
    let coordinator =
        HydrationCoordinator::new(Arc::clone(&backend) as Arc<dyn CloudContentBackend>);
    let request = HydrationRequest::whole(
        fixture.moved_file().key().clone(),
        content.revision,
        16,
        generation(1),
    );
    let first = coordinator
        .request(request.clone())
        .expect("first whole waiter registration should succeed");
    let second = coordinator
        .request(request)
        .expect("second whole waiter registration should succeed");

    let (first, second) = tokio::join!(first.wait(), second.wait());
    assert_eq!(
        first.expect("first whole hydration should succeed").bytes(),
        &content.bytes
    );
    assert_eq!(
        second
            .expect("second whole hydration should succeed")
            .bytes(),
        &content.bytes
    );
    let requests = backend.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].read_range(), ContentReadRange::Whole);
}

#[tokio::test]
async fn overlapping_ranges_reuse_existing_work_and_fetch_only_the_gap() {
    let (fixture, content) = content_fixture();
    let backend = Arc::new(RecordingContentBackend::new(vec![content.clone()]));
    let coordinator =
        HydrationCoordinator::new(Arc::clone(&backend) as Arc<dyn CloudContentBackend>);
    let first = coordinator
        .request(request(
            &fixture,
            content.revision.clone(),
            0,
            8,
            1,
            generation(1),
        ))
        .expect("first waiter registration should succeed");
    let second = coordinator
        .request(request(&fixture, content.revision, 4, 8, 1, generation(1)))
        .expect("overlapping waiter registration should succeed");

    let (first, second) = tokio::join!(first.wait(), second.wait());
    assert_eq!(
        first
            .expect("first hydration should succeed")
            .bytes()
            .as_ref(),
        b"01234567"
    );
    assert_eq!(
        second
            .expect("second hydration should succeed")
            .bytes()
            .as_ref(),
        b"456789ab"
    );

    let mut ranges = backend
        .requests()
        .into_iter()
        .map(|request| match request.read_range() {
            ContentReadRange::Range(range) => (range.offset(), range.length()),
            ContentReadRange::Whole => panic!("overlap test should use range reads"),
        })
        .collect::<Vec<_>>();
    ranges.sort_unstable();
    assert_eq!(ranges, vec![(0, 8), (8, 4)]);
}

#[tokio::test]
async fn physical_alignment_expands_backend_read_but_waiter_gets_exact_bytes() {
    let (fixture, content) = content_fixture();
    let backend = Arc::new(RecordingContentBackend::new(vec![content.clone()]));
    let coordinator =
        HydrationCoordinator::new(Arc::clone(&backend) as Arc<dyn CloudContentBackend>);
    let waiter = coordinator
        .request(request(&fixture, content.revision, 3, 3, 4, generation(1)))
        .expect("aligned waiter registration should succeed");

    let response = waiter.wait().await.expect("hydration should succeed");
    assert_eq!(response.offset(), 3);
    assert_eq!(response.bytes().as_ref(), b"345");
    let requests = backend.requests();
    assert_eq!(requests.len(), 1);
    assert!(matches!(
        requests[0].read_range(),
        ContentReadRange::Range(read) if read.offset() == 0 && read.length() == 8
    ));
}

#[tokio::test]
async fn different_revisions_and_session_generations_never_share_work() {
    let (fixture, first_content) = content_fixture();
    let second_content = RevisionContent {
        revision: revision("content-v-next"),
        bytes: Bytes::from_static(b"ABCDEFGHIJKLMNOP"),
    };
    let backend = Arc::new(RecordingContentBackend::new(vec![
        first_content.clone(),
        second_content.clone(),
    ]));
    let coordinator =
        HydrationCoordinator::new(Arc::clone(&backend) as Arc<dyn CloudContentBackend>);
    let revision_one = coordinator
        .request(request(
            &fixture,
            first_content.revision,
            0,
            4,
            1,
            generation(1),
        ))
        .expect("first revision registration should succeed");
    let revision_two = coordinator
        .request(request(
            &fixture,
            second_content.revision.clone(),
            0,
            4,
            1,
            generation(1),
        ))
        .expect("second revision registration should succeed");
    let new_session = coordinator
        .request(request(
            &fixture,
            second_content.revision,
            0,
            4,
            1,
            generation(2),
        ))
        .expect("new session registration should succeed");

    let (revision_one, revision_two, new_session) =
        tokio::join!(revision_one.wait(), revision_two.wait(), new_session.wait());
    assert_eq!(
        revision_one
            .expect("first revision should succeed")
            .bytes()
            .as_ref(),
        b"0123"
    );
    assert_eq!(
        revision_two
            .expect("second revision should succeed")
            .bytes()
            .as_ref(),
        b"ABCD"
    );
    assert_eq!(
        new_session
            .expect("new session should succeed")
            .bytes()
            .as_ref(),
        b"ABCD"
    );
    assert_eq!(backend.requests().len(), 3);
}

#[tokio::test]
async fn backend_revision_drift_fails_the_shared_assembly() {
    let (fixture, content) = content_fixture();
    let backend = Arc::new(
        RecordingContentBackend::new(vec![content.clone()])
            .with_response_revision(revision("wrong-revision")),
    );
    let coordinator =
        HydrationCoordinator::new(Arc::clone(&backend) as Arc<dyn CloudContentBackend>);
    let waiter = coordinator
        .request(request(&fixture, content.revision, 0, 4, 1, generation(1)))
        .expect("waiter registration should succeed");

    let error = waiter
        .wait()
        .await
        .expect_err("revision drift must fail hydration");
    assert!(matches!(error, HydrationError::Contract(_)));
}
