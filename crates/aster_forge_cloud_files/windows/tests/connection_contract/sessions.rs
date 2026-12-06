//! Session transitions, request leases and the closing fence.

use super::*;

#[test]
fn session_transition_matrix_rejects_stale_and_post_close_ingress() {
    let session = WindowsConnectionSession::new(generation(9));
    assert_eq!(session.state(), SessionState::Accepting);
    assert_eq!(session.active_callbacks(), 0);
    assert!(matches!(
        session.mark_disconnected(),
        Err(WindowsCloudFilesError::InvalidConnectionTransition {
            from: SessionState::Accepting,
            to: SessionState::Draining
        })
    ));
    assert!(matches!(
        session.begin_callback(generation(8)),
        Err(WindowsCloudFilesError::StaleConnectionGeneration {
            expected: 9,
            actual: 8
        })
    ));
    assert_eq!(session.active_callbacks(), 0);

    let first = session
        .begin_callback(generation(9))
        .expect("active generation should accept callback");
    let second = session
        .begin_callback(generation(9))
        .expect("active generation should accept concurrent callback");
    assert_eq!(first.generation(), generation(9));
    assert_eq!(session.active_callbacks(), 2);

    assert!(session.begin_closing());
    assert!(!session.begin_closing());
    assert_eq!(session.state(), SessionState::Closing);
    assert!(matches!(
        session.begin_callback(generation(9)),
        Err(WindowsCloudFilesError::ConnectionNotAccepting {
            state: SessionState::Closing
        })
    ));

    session
        .mark_disconnected()
        .expect("closing session should begin draining");
    assert_eq!(session.state(), SessionState::Draining);
    assert!(first.accepts_completion(&session));
    first.release();
    assert_eq!(session.state(), SessionState::Draining);
    assert_eq!(session.active_callbacks(), 1);
    drop(second);
    assert_eq!(session.state(), SessionState::Closed);
    assert_eq!(session.active_callbacks(), 0);
    assert!(session.mark_disconnected().is_ok());
    assert!(!session.begin_closing());
    assert!(matches!(
        session.begin_callback(generation(9)),
        Err(WindowsCloudFilesError::ConnectionNotAccepting {
            state: SessionState::Closed
        })
    ));
}

#[test]
fn disconnect_without_inflight_callbacks_closes_immediately() {
    let session = WindowsConnectionSession::new(generation(1));
    assert!(session.begin_closing());
    session
        .mark_disconnected()
        .expect("closing session should disconnect");
    assert_eq!(session.state(), SessionState::Closed);
    assert_eq!(session.active_callbacks(), 0);
}

#[test]
fn request_owns_the_lease_until_worker_releases_or_drops_it() {
    let session = WindowsConnectionSession::new(generation(7));
    let lease = session
        .begin_callback(generation(7))
        .expect("callback should be accepted");
    let request = WindowsCallbackRequest::detached_fetch_data(
        WindowsFetchDataSnapshot::new(
            info_snapshot(),
            WindowsFetchDataFlags::default(),
            WindowsCallbackRange::exact(0, 1).expect("range should be valid"),
            None,
            0,
            0,
        ),
        lease,
    )
    .expect("snapshot and lease generations should match");
    assert_eq!(request.generation(), generation(7));
    let WindowsCallbackRequest::FetchData(fetch) = &request else {
        panic!("fetch constructor must create the fetch variant");
    };
    assert_eq!(fetch.snapshot().required_range().offset(), 0);
    assert!(!fetch.terminal_attempted());
    assert!(fetch.lease().accepts_completion(&session));
    assert_eq!(session.active_callbacks(), 1);
    assert!(session.begin_closing());
    session
        .mark_disconnected()
        .expect("session should start draining");
    assert_eq!(session.state(), SessionState::Draining);
    drop(request);
    assert_eq!(session.state(), SessionState::Closed);
}

#[test]
fn request_constructor_rejects_snapshot_and_lease_generation_mismatch() {
    let session = WindowsConnectionSession::new(generation(8));
    let lease = session
        .begin_callback(generation(8))
        .expect("generation eight should accept its callback");
    let result = WindowsCallbackRequest::detached_fetch_data(
        WindowsFetchDataSnapshot::new(
            info_snapshot(),
            WindowsFetchDataFlags::default(),
            WindowsCallbackRange::exact(0, 1).expect("range should be valid"),
            None,
            0,
            0,
        ),
        lease,
    );
    assert!(matches!(
        result,
        Err(WindowsCloudFilesError::StaleConnectionGeneration {
            expected: 8,
            actual: 7
        })
    ));
    assert_eq!(session.active_callbacks(), 0);
}

#[test]
fn cancel_request_constructor_binds_snapshot_accessors_and_lease() {
    let session = WindowsConnectionSession::new(generation(7));
    assert_eq!(session.generation(), generation(7));
    let lease = session
        .begin_callback(generation(7))
        .expect("generation seven should accept cancellation");
    assert!(format!("{lease:?}").contains("generation"));
    let range = WindowsCallbackRange::exact(4, 4).expect("range should be valid");
    let request = WindowsCallbackRequest::cancel_fetch_data(
        WindowsCancelFetchDataSnapshot::new(
            info_snapshot(),
            WindowsCancelFetchDataFlags::IO_ABORTED,
            range,
        ),
        lease,
    )
    .expect("snapshot and lease generations should match");
    assert_eq!(request.info().generation(), generation(7));
    let WindowsCallbackRequest::CancelFetchData(cancel) = &request else {
        panic!("cancel constructor must create the cancellation variant");
    };
    assert_eq!(cancel.snapshot().range(), range);
    assert_eq!(
        cancel.snapshot().flags(),
        WindowsCancelFetchDataFlags::IO_ABORTED
    );
    assert!(cancel.lease().accepts_completion(&session));
    drop(request);
    assert_eq!(session.active_callbacks(), 0);
}

#[test]
fn closing_fence_is_shared_across_threads_and_rejects_all_late_callbacks() {
    let session = Arc::new(WindowsConnectionSession::new(generation(11)));
    assert!(session.begin_closing());

    let handles = (0..32)
        .map(|_| {
            let session = session.clone();
            thread::spawn(move || session.begin_callback(generation(11)))
        })
        .collect::<Vec<_>>();
    for handle in handles {
        assert!(matches!(
            handle.join().expect("callback thread should not panic"),
            Err(WindowsCloudFilesError::ConnectionNotAccepting {
                state: SessionState::Closing
            })
        ));
    }
    assert_eq!(session.active_callbacks(), 0);
    session
        .mark_disconnected()
        .expect("session should close after native disconnect");
    assert_eq!(session.state(), SessionState::Closed);
}

#[test]
fn old_generation_completion_never_becomes_current_for_reconnected_session() {
    let old = WindowsConnectionSession::new(generation(20));
    let old_lease = old
        .begin_callback(generation(20))
        .expect("old session should accept work before closing");
    assert!(old.begin_closing());
    old.mark_disconnected()
        .expect("old session should drain after disconnect");

    let current = WindowsConnectionSession::new(generation(21));
    assert!(old_lease.accepts_completion(&old));
    assert!(!old_lease.accepts_completion(&current));

    drop(old_lease);
    assert_eq!(old.state(), SessionState::Closed);
    assert_eq!(current.state(), SessionState::Accepting);
}
