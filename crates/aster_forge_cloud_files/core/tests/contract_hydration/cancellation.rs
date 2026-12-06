//! Waiter cancellation and terminal outcomes.

use super::*;

#[tokio::test]
async fn cancelling_one_waiter_keeps_shared_backend_work_for_other_waiters() {
    let (fixture, content) = content_fixture();
    let backend = Arc::new(BlockingContentBackend::new(content.clone()));
    let coordinator =
        HydrationCoordinator::new(Arc::clone(&backend) as Arc<dyn CloudContentBackend>);
    let request = request(&fixture, content.revision, 0, 8, 1, generation(1));
    let first = coordinator
        .request(request.clone())
        .expect("first waiter registration should succeed");
    let first_cancel = first.cancellation_handle();
    let second = coordinator
        .request(request)
        .expect("second waiter registration should succeed");
    let first_task = tokio::spawn(first.wait());
    let second_task = tokio::spawn(second.wait());
    wait_until_started(&backend, 1).await;

    assert_eq!(
        first_cancel.cancel(),
        HydrationCancellationOutcome::Cancelled
    );
    assert_eq!(
        first_cancel.cancel(),
        HydrationCancellationOutcome::AlreadyCancelled
    );
    backend.release();

    assert_eq!(
        first_task
            .await
            .expect("first waiter task should join")
            .expect_err("first waiter should be cancelled"),
        HydrationError::Cancelled
    );
    assert_eq!(
        second_task
            .await
            .expect("second waiter task should join")
            .expect("second waiter should complete")
            .bytes()
            .as_ref(),
        b"01234567"
    );
    assert_eq!(backend.started(), 1);
    assert_eq!(backend.completed(), 1);
    assert_eq!(backend.cancelled(), 0);
}

#[tokio::test]
async fn subset_cancellation_releases_only_the_unshared_range_gap() {
    let (fixture, content) = content_fixture();
    let backend = Arc::new(BlockingContentBackend::new(content.clone()));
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
    let second_cancel = second.cancellation_handle();
    let first_task = tokio::spawn(first.wait());
    let second_task = tokio::spawn(second.wait());
    wait_until_started(&backend, 2).await;

    assert_eq!(
        second_cancel.cancel(),
        HydrationCancellationOutcome::Cancelled
    );
    for _ in 0..20 {
        if backend.cancelled() == 1 {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(backend.cancelled(), 1);
    backend.release();

    assert_eq!(
        first_task
            .await
            .expect("first waiter task should join")
            .expect("shared range should still complete")
            .bytes()
            .as_ref(),
        b"01234567"
    );
    assert!(matches!(
        second_task.await.expect("second waiter task should join"),
        Err(HydrationError::Cancelled)
    ));
    assert_eq!(backend.started(), 2);
    assert_eq!(backend.completed(), 1);

    let mut ranges = backend
        .requests()
        .into_iter()
        .map(|request| match request.read_range() {
            ContentReadRange::Range(range) => (range.offset(), range.length()),
            ContentReadRange::Whole => panic!("subset cancellation should use range reads"),
        })
        .collect::<Vec<_>>();
    ranges.sort_unstable();
    assert_eq!(ranges, vec![(0, 8), (8, 4)]);
}

#[tokio::test]
async fn cancelling_every_waiter_drops_the_unowned_backend_future() {
    let (fixture, content) = content_fixture();
    let backend = Arc::new(BlockingContentBackend::new(content.clone()));
    let coordinator =
        HydrationCoordinator::new(Arc::clone(&backend) as Arc<dyn CloudContentBackend>);
    let request = request(&fixture, content.revision, 0, 8, 1, generation(1));
    let first = coordinator
        .request(request.clone())
        .expect("first waiter registration should succeed");
    let first_cancel = first.cancellation_handle();
    let second = coordinator
        .request(request)
        .expect("second waiter registration should succeed");
    let second_cancel = second.cancellation_handle();
    let first_task = tokio::spawn(first.wait());
    let second_task = tokio::spawn(second.wait());
    wait_until_started(&backend, 1).await;

    assert_eq!(
        first_cancel.cancel(),
        HydrationCancellationOutcome::Cancelled
    );
    assert_eq!(
        second_cancel.cancel(),
        HydrationCancellationOutcome::Cancelled
    );
    assert!(matches!(
        first_task.await.expect("first waiter task should join"),
        Err(HydrationError::Cancelled)
    ));
    assert!(matches!(
        second_task.await.expect("second waiter task should join"),
        Err(HydrationError::Cancelled)
    ));
    for _ in 0..20 {
        if backend.cancelled() == 1 {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(backend.started(), 1);
    assert_eq!(backend.completed(), 0);
    assert_eq!(backend.cancelled(), 1);
}

#[tokio::test]
async fn cancellation_and_completion_produce_one_terminal_outcome() {
    let (fixture, content) = content_fixture();
    let backend = Arc::new(BlockingContentBackend::new(content.clone()));
    let coordinator =
        HydrationCoordinator::new(Arc::clone(&backend) as Arc<dyn CloudContentBackend>);
    let waiter = coordinator
        .request(request(&fixture, content.revision, 0, 4, 1, generation(1)))
        .expect("waiter registration should succeed");
    let cancellation = waiter.cancellation_handle();
    let task = tokio::spawn(waiter.wait());
    wait_until_started(&backend, 1).await;
    backend.release();
    let response = task
        .await
        .expect("waiter task should join")
        .expect("completion should win");
    assert_eq!(response.bytes().as_ref(), b"0123");
    assert_eq!(
        cancellation.cancel(),
        HydrationCancellationOutcome::AlreadyCompleted
    );
}

#[tokio::test]
async fn cancellation_before_poll_never_starts_backend_work() {
    let (fixture, content) = content_fixture();
    let backend = Arc::new(RecordingContentBackend::new(vec![content.clone()]));
    let coordinator =
        HydrationCoordinator::new(Arc::clone(&backend) as Arc<dyn CloudContentBackend>);
    let waiter = coordinator
        .request(request(&fixture, content.revision, 0, 4, 1, generation(1)))
        .expect("waiter should register");
    let cancellation = waiter.cancellation_handle();
    assert_eq!(
        cancellation.cancel(),
        HydrationCancellationOutcome::Cancelled
    );
    assert_eq!(
        cancellation.cancel(),
        HydrationCancellationOutcome::AlreadyCancelled
    );
    assert_eq!(waiter.wait().await, Err(HydrationError::Cancelled));
    assert_eq!(
        backend.requests(),
        [] as [aster_forge_cloud_files_core::ContentReadRequest; 0]
    );
}

#[tokio::test]
async fn dropping_cancellation_handle_does_not_cancel_waiter() {
    let (fixture, content) = content_fixture();
    let backend = Arc::new(RecordingContentBackend::new(vec![content.clone()]));
    let coordinator =
        HydrationCoordinator::new(Arc::clone(&backend) as Arc<dyn CloudContentBackend>);
    let waiter = coordinator
        .request(request(&fixture, content.revision, 0, 4, 1, generation(1)))
        .expect("waiter should register");
    drop(waiter.cancellation_handle());
    assert_eq!(
        waiter
            .wait()
            .await
            .expect("waiter should complete")
            .bytes()
            .as_ref(),
        b"0123"
    );
}

#[tokio::test]
async fn dropping_unpolled_waiter_releases_work_and_next_request_starts_fresh() {
    let (fixture, content) = content_fixture();
    let backend = Arc::new(RecordingContentBackend::new(vec![content.clone()]));
    let coordinator =
        HydrationCoordinator::new(Arc::clone(&backend) as Arc<dyn CloudContentBackend>);
    let request = request(&fixture, content.revision, 0, 4, 1, generation(1));
    let abandoned = coordinator
        .request(request.clone())
        .expect("abandoned waiter should register");
    drop(abandoned);
    assert_eq!(
        backend.requests(),
        [] as [aster_forge_cloud_files_core::ContentReadRequest; 0]
    );

    let replacement = coordinator
        .request(request)
        .expect("replacement waiter should register");
    assert_eq!(
        replacement
            .wait()
            .await
            .expect("replacement should complete")
            .bytes()
            .as_ref(),
        b"0123"
    );
    assert_eq!(backend.requests().len(), 1);
}

#[tokio::test]
async fn completed_work_is_removed_and_same_request_later_starts_fresh() {
    let (fixture, content) = content_fixture();
    let backend = Arc::new(RecordingContentBackend::new(vec![content.clone()]));
    let coordinator =
        HydrationCoordinator::new(Arc::clone(&backend) as Arc<dyn CloudContentBackend>);
    let request = request(&fixture, content.revision, 0, 4, 1, generation(1));
    coordinator
        .request(request.clone())
        .expect("first waiter should register")
        .wait()
        .await
        .expect("first waiter should complete");
    coordinator
        .request(request)
        .expect("second waiter should register")
        .wait()
        .await
        .expect("second waiter should complete");
    assert_eq!(backend.requests().len(), 2);
}

#[test]
fn waiter_drop_after_coordinator_drop_is_self_contained() {
    let (fixture, content) = content_fixture();
    let backend = Arc::new(RecordingContentBackend::new(vec![content.clone()]));
    let coordinator = HydrationCoordinator::new(backend as Arc<dyn CloudContentBackend>);
    let waiter = coordinator
        .request(request(&fixture, content.revision, 0, 4, 1, generation(1)))
        .expect("waiter should register");
    drop(coordinator);
    drop(waiter);
}
