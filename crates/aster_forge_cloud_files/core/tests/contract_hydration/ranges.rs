//! Range boundaries at and beyond end of file, and composing ranges from existing work.
#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use super::*;

#[tokio::test]
async fn range_at_eof_still_checks_the_requested_revision() {
    let (fixture, content) = content_fixture();
    let backend = Arc::new(RecordingContentBackend::new(vec![content.clone()]));
    let coordinator =
        HydrationCoordinator::new(Arc::clone(&backend) as Arc<dyn CloudContentBackend>);
    let waiter = coordinator
        .request(request(&fixture, content.revision, 16, 4, 1, generation(1)))
        .expect("EOF waiter registration should succeed");

    let response = waiter.wait().await.expect("EOF hydration should succeed");
    assert_eq!(response.offset(), 16);
    assert!(response.bytes().is_empty());
    let requests = backend.requests();
    assert_eq!(requests.len(), 1);
    assert!(matches!(
        requests[0].read_range(),
        ContentReadRange::Range(range) if range.offset() == 16 && range.length() == 4
    ));
}

#[tokio::test]
async fn range_beyond_eof_is_rejected_before_backend_work() {
    let (fixture, content) = content_fixture();
    let backend = Arc::new(RecordingContentBackend::new(vec![content.clone()]));
    let coordinator =
        HydrationCoordinator::new(Arc::clone(&backend) as Arc<dyn CloudContentBackend>);
    let Err(error) =
        coordinator.request(request(&fixture, content.revision, 17, 1, 1, generation(1)))
    else {
        panic!("range beyond EOF should be rejected");
    };

    assert!(matches!(
        error,
        HydrationError::Backend(backend_error)
            if backend_error.kind() == CloudBackendErrorKind::InvalidRequest
    ));
    assert_eq!(
        backend.requests(),
        [] as [aster_forge_cloud_files_core::ContentReadRequest; 0]
    );
}

#[tokio::test]
async fn zero_byte_whole_file_and_duplicate_eof_ranges_share_and_return_empty_bytes() {
    let fixture = SyntheticBackend::full();
    let empty_revision = revision("empty-content");
    let backend = Arc::new(RecordingContentBackend::new(vec![RevisionContent {
        revision: empty_revision.clone(),
        bytes: Bytes::new(),
    }]));
    let coordinator =
        HydrationCoordinator::new(Arc::clone(&backend) as Arc<dyn CloudContentBackend>);
    let whole = coordinator
        .request(HydrationRequest::whole(
            fixture.moved_file().key().clone(),
            empty_revision,
            0,
            generation(1),
        ))
        .expect("empty whole waiter should register");
    let result = whole
        .wait()
        .await
        .expect("empty whole hydration should succeed");
    assert_eq!(result.offset(), 0);
    assert!(result.bytes().is_empty());
    assert!(result.is_complete_file());

    let (fixture, content) = content_fixture();
    let backend = Arc::new(RecordingContentBackend::new(vec![content.clone()]));
    let coordinator =
        HydrationCoordinator::new(Arc::clone(&backend) as Arc<dyn CloudContentBackend>);
    let request = request(&fixture, content.revision, 16, 4, 4, generation(1));
    let first = coordinator
        .request(request.clone())
        .expect("first EOF waiter should register");
    let second = coordinator
        .request(request)
        .expect("second EOF waiter should register");
    let (first, second) = tokio::join!(first.wait(), second.wait());
    assert!(
        first
            .expect("first EOF waiter should succeed")
            .bytes()
            .is_empty()
    );
    assert!(
        second
            .expect("second EOF waiter should succeed")
            .bytes()
            .is_empty()
    );
    assert_eq!(backend.requests().len(), 1);
}

#[tokio::test]
async fn disjoint_ranges_use_independent_backend_work() {
    let (fixture, content) = content_fixture();
    let backend = Arc::new(RecordingContentBackend::new(vec![content.clone()]));
    let coordinator =
        HydrationCoordinator::new(Arc::clone(&backend) as Arc<dyn CloudContentBackend>);
    let first = coordinator
        .request(request(
            &fixture,
            content.revision.clone(),
            0,
            4,
            1,
            generation(1),
        ))
        .expect("first waiter should register");
    let second = coordinator
        .request(request(&fixture, content.revision, 8, 4, 1, generation(1)))
        .expect("second waiter should register");
    let (first, second) = tokio::join!(first.wait(), second.wait());
    assert_eq!(
        first.expect("first should succeed").bytes().as_ref(),
        b"0123"
    );
    assert_eq!(
        second.expect("second should succeed").bytes().as_ref(),
        b"89ab"
    );
    assert_eq!(backend.requests().len(), 2);
}

#[tokio::test]
async fn subset_range_reuses_one_existing_backend_read() {
    let (fixture, content) = content_fixture();
    let backend = Arc::new(RecordingContentBackend::new(vec![content.clone()]));
    let coordinator =
        HydrationCoordinator::new(Arc::clone(&backend) as Arc<dyn CloudContentBackend>);
    let outer = coordinator
        .request(request(
            &fixture,
            content.revision.clone(),
            2,
            10,
            1,
            generation(1),
        ))
        .expect("outer waiter should register");
    let inner = coordinator
        .request(request(&fixture, content.revision, 4, 3, 1, generation(1)))
        .expect("inner waiter should register");
    let (outer, inner) = tokio::join!(outer.wait(), inner.wait());
    assert_eq!(
        outer.expect("outer should succeed").bytes().as_ref(),
        b"23456789ab"
    );
    assert_eq!(
        inner.expect("inner should succeed").bytes().as_ref(),
        b"456"
    );
    assert_eq!(backend.requests().len(), 1);
}

#[tokio::test]
async fn whole_file_work_can_satisfy_a_range_waiter_without_a_second_read() {
    let (fixture, content) = content_fixture();
    let backend = Arc::new(RecordingContentBackend::new(vec![content.clone()]));
    let coordinator =
        HydrationCoordinator::new(Arc::clone(&backend) as Arc<dyn CloudContentBackend>);
    let whole = coordinator
        .request(HydrationRequest::whole(
            fixture.moved_file().key().clone(),
            content.revision.clone(),
            16,
            generation(1),
        ))
        .expect("whole waiter should register");
    let range_waiter = coordinator
        .request(request(&fixture, content.revision, 5, 4, 1, generation(1)))
        .expect("range waiter should register");
    let (whole, range_result) = tokio::join!(whole.wait(), range_waiter.wait());
    assert_eq!(
        whole.expect("whole should succeed").bytes().as_ref(),
        b"0123456789abcdef"
    );
    assert_eq!(
        range_result.expect("range should succeed").bytes().as_ref(),
        b"5678"
    );
    assert_eq!(backend.requests().len(), 1);
}

#[tokio::test]
async fn range_after_overlapping_range_and_whole_work_skips_the_covered_inner_dependency() {
    let (fixture, content) = content_fixture();
    let backend = Arc::new(RecordingContentBackend::new(vec![content.clone()]));
    let coordinator =
        HydrationCoordinator::new(Arc::clone(&backend) as Arc<dyn CloudContentBackend>);
    let inner = coordinator
        .request(request(
            &fixture,
            content.revision.clone(),
            2,
            2,
            1,
            generation(1),
        ))
        .expect("inner waiter should register");
    let whole = coordinator
        .request(HydrationRequest::whole(
            fixture.moved_file().key().clone(),
            content.revision.clone(),
            16,
            generation(1),
        ))
        .expect("whole waiter should register");
    let covered = coordinator
        .request(request(&fixture, content.revision, 0, 8, 1, generation(1)))
        .expect("covered waiter should register");

    let (inner, whole, covered) = tokio::join!(inner.wait(), whole.wait(), covered.wait());
    assert_eq!(
        inner
            .expect("inner hydration should succeed")
            .bytes()
            .as_ref(),
        b"23"
    );
    assert_eq!(
        whole
            .expect("whole hydration should succeed")
            .bytes()
            .as_ref(),
        content.bytes.as_ref()
    );
    assert_eq!(
        covered
            .expect("covered hydration should succeed")
            .bytes()
            .as_ref(),
        b"01234567"
    );
    assert_eq!(backend.requests().len(), 2);
}

#[tokio::test]
async fn one_range_can_join_two_existing_segments_and_fetch_only_the_middle_gap() {
    let (fixture, content) = content_fixture();
    let backend = Arc::new(RecordingContentBackend::new(vec![content.clone()]));
    let coordinator =
        HydrationCoordinator::new(Arc::clone(&backend) as Arc<dyn CloudContentBackend>);
    let left = coordinator
        .request(request(
            &fixture,
            content.revision.clone(),
            0,
            4,
            1,
            generation(1),
        ))
        .expect("left waiter should register");
    let right = coordinator
        .request(request(
            &fixture,
            content.revision.clone(),
            8,
            4,
            1,
            generation(1),
        ))
        .expect("right waiter should register");
    let joined = coordinator
        .request(request(&fixture, content.revision, 0, 12, 1, generation(1)))
        .expect("joined waiter should register");

    let (left, right, joined) = tokio::join!(left.wait(), right.wait(), joined.wait());
    assert_eq!(left.expect("left should succeed").bytes().as_ref(), b"0123");
    assert_eq!(
        right.expect("right should succeed").bytes().as_ref(),
        b"89ab"
    );
    assert_eq!(
        joined.expect("joined should succeed").bytes().as_ref(),
        b"0123456789ab"
    );
    let mut ranges = backend
        .requests()
        .into_iter()
        .map(|request| match request.read_range() {
            ContentReadRange::Range(range) => (range.offset(), range.length()),
            ContentReadRange::Whole => unreachable!("fixture uses range reads"),
        })
        .collect::<Vec<_>>();
    ranges.sort_unstable();
    assert_eq!(ranges, vec![(0, 4), (4, 4), (8, 4)]);
}

#[tokio::test]
async fn one_range_can_fill_two_gaps_around_existing_segments() {
    let (fixture, content) = content_fixture();
    let backend = Arc::new(RecordingContentBackend::new(vec![content.clone()]));
    let coordinator =
        HydrationCoordinator::new(Arc::clone(&backend) as Arc<dyn CloudContentBackend>);
    let middle = coordinator
        .request(request(
            &fixture,
            content.revision.clone(),
            4,
            4,
            1,
            generation(1),
        ))
        .expect("middle waiter should register");
    let tail = coordinator
        .request(request(
            &fixture,
            content.revision.clone(),
            12,
            4,
            1,
            generation(1),
        ))
        .expect("tail waiter should register");
    let whole_range = coordinator
        .request(request(&fixture, content.revision, 0, 16, 1, generation(1)))
        .expect("covering waiter should register");
    let (_, _, whole_range) = tokio::join!(middle.wait(), tail.wait(), whole_range.wait());
    assert_eq!(
        whole_range
            .expect("covering request should succeed")
            .bytes()
            .as_ref(),
        b"0123456789abcdef"
    );
    let mut ranges = backend
        .requests()
        .into_iter()
        .map(|request| match request.read_range() {
            ContentReadRange::Range(range) => (range.offset(), range.length()),
            ContentReadRange::Whole => unreachable!("fixture uses range reads"),
        })
        .collect::<Vec<_>>();
    ranges.sort_unstable();
    assert_eq!(ranges, vec![(0, 4), (4, 4), (8, 4), (12, 4)]);
}
