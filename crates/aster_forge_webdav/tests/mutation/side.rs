//! Which URL a failure is reported under: the side of the step it names.

#![expect(
    clippy::indexing_slicing,
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use aster_forge_utils::http_validators::Existence;
use aster_forge_webdav::{
    methods::mutation::DavMutationOutcome, methods::resource::DavMutationFailure,
    ports::backend::DavLockRefusal,
};

use super::*;

fn tree() -> Enumerator {
    Enumerator::default()
        .with("/source/", vec![Entry::collection("nested")])
        .with("/source/nested/", vec![Entry::file("b.txt")])
}

fn run(
    request: DavMutationRequest,
    enumerator: &Enumerator,
    port: &impl DavMutationPort,
) -> DavMutationOutcome {
    futures::executor::block_on(execute_recursive_mutation(
        request,
        enumerator,
        port,
        &DavNeverCancelled,
        limits(16, 16, 4, 4, 8),
    ))
}

/// The refusal of the lock on `lock_root`, found when checking `checked`.
fn token_not_submitted(lock_root: &str, checked: &str) -> DavLockRefusal {
    DavLockRefusal::TokenNotSubmitted {
        lock_root: DavPath::new(lock_root).unwrap(),
        checked: Some(DavPath::new(checked).unwrap()),
    }
}

/// The status and body of the response.
fn response(outcome: &DavMutationOutcome) -> (StatusCode, String) {
    let response =
        mutation_outcome_response("/webdav", outcome, DavMultiStatusLimits::default()).unwrap();
    let body = match response.body {
        DavResponseBody::Bytes(body) => String::from_utf8(body.to_vec()).unwrap(),
        _ => String::new(),
    };
    (response.status, body)
}

/// RFC 4918 §9.9.4: "if a source resource was locked and could not be moved, then the source
/// resource URL appears with the 423 (Locked) status". A locked destination appears under its own
/// URL. The backend reports only the refusal; Forge reads the side from the lock it names.
#[test]
fn rfc4918_9_9_4_a_locked_member_is_reported_under_the_url_of_its_side() {
    for (lock_root, reported, other) in [
        (
            "/source/nested/",
            "/source/nested/b.txt",
            "/destination/nested/b.txt",
        ),
        (
            "/destination/nested/",
            "/destination/nested/b.txt",
            "/source/nested/b.txt",
        ),
    ] {
        let port = Port::default().failing(
            "/destination/nested/b.txt",
            DavMutationStepError::Locked(token_not_submitted(lock_root, reported)),
        );
        let outcome = run(request(DavMutationOperation::Move), &tree(), &port);

        assert_eq!(
            outcome.failures,
            [DavMutationFailure::locked(
                DavPath::new(reported).unwrap(),
                DavPath::new(lock_root).unwrap(),
            )]
        );
        let (status, body) = response(&outcome);
        assert_eq!(status, StatusCode::MULTI_STATUS);
        assert!(
            body.contains(&format!("<D:href>/webdav{reported}</D:href>")),
            "{body}"
        );
        assert!(!body.contains(&format!("/webdav{other}")), "{body}");
        assert!(body.contains("423"), "{body}");
    }
}

/// RFC 4918 §9.9.2 and §9.9.4: the source of a MOVE is its Request-URI. When it alone fails and
/// nothing was moved, its status is the response, not a 207. The same holds for the destination.
#[test]
fn rfc4918_9_9_4_a_failure_of_the_request_uri_is_the_status_of_the_request() {
    let file_move = DavMutationRequest {
        operation: DavMutationOperation::Move,
        source: DavPath::new("/from.txt").unwrap(),
        source_kind: DavResourceKind::File,
        destination: Some(DavPath::new("/to.txt").unwrap()),
        destination_kind: None,
        destination_before: Existence::Missing,
        overwrite: DavOverwrite::Allowed,
        depth: DavTreeDepth::Infinity,
    };
    for (lock_root, path) in [("/", "/from.txt"), ("/to.txt", "/to.txt")] {
        let port = Port::default().failing(
            "/to.txt",
            DavMutationStepError::Locked(token_not_submitted(lock_root, path)),
        );
        let outcome = run(file_move.clone(), &Enumerator::default(), &port);

        assert_eq!(outcome.failures[0].path().as_str(), path);
        let (status, body) = response(&outcome);
        assert_eq!(status, StatusCode::LOCKED, "{body}");
        assert!(body.contains("lock-token-submitted"), "{body}");
        assert!(
            body.contains(&format!("<D:href>/webdav{lock_root}</D:href>")),
            "{body}"
        );
    }
}

/// A deletion has one resource, and either side names it.
#[test]
fn rfc4918_9_6_1_either_side_names_the_resource_of_a_deletion() {
    for role in [
        DavMutationTargetRole::Source,
        DavMutationTargetRole::Destination,
    ] {
        let port = Port::default().failing(
            "/source/nested/b.txt",
            DavMutationStepError::status(role, 403),
        );
        let outcome = run(request(DavMutationOperation::Delete), &tree(), &port);

        assert_eq!(
            outcome.failures,
            [DavMutationFailure::status(
                DavPath::new("/source/nested/b.txt").unwrap(),
                403,
            )]
        );
    }
}

/// An error of the whole-tree attempt names one of its two roots. For a file that replaces a
/// collection, the destination root is the file's own path.
#[test]
fn rfc4918_9_9_4_a_tree_transfer_error_is_reported_under_the_root_of_its_side() {
    struct Failing(DavMutationStepError);

    impl DavMutationPort for Failing {
        fn transfer_tree(
            &self,
            _transfer: DavTreeTransfer<'_>,
        ) -> impl Future<Output = Result<DavTreeTransferOutcome, DavMutationStepError>> {
            std::future::ready(Err(self.0.clone()))
        }

        fn execute(
            &self,
            _command: DavMutationCommand,
        ) -> impl Future<Output = Result<(), DavMutationStepError>> {
            std::future::ready(Ok(()))
        }
    }

    let replacement = DavMutationRequest {
        operation: DavMutationOperation::Move,
        source: DavPath::new("/from.txt").unwrap(),
        source_kind: DavResourceKind::File,
        destination: Some(DavPath::new("/to/").unwrap()),
        destination_kind: Some(DavResourceKind::Collection),
        destination_before: Existence::Exists,
        overwrite: DavOverwrite::Allowed,
        depth: DavTreeDepth::Infinity,
    };
    for (request, source, destination) in [
        (
            request(DavMutationOperation::Move),
            "/source/",
            "/destination/",
        ),
        (replacement, "/from.txt", "/to"),
    ] {
        for reported in [source, destination] {
            let port = Failing(DavMutationStepError::Locked(token_not_submitted(
                reported, reported,
            )));
            let outcome = run(request.clone(), &tree(), &port);

            assert_eq!(outcome.failures.len(), 1);
            assert_eq!(outcome.failures[0].path().as_str(), reported);
            assert_eq!(response(&outcome).0, StatusCode::LOCKED);
        }
    }
}

#[test]
fn root_lock_failure_is_direct_423_with_lock_root() {
    futures::executor::block_on(async {
        let destination = DavPath::new("/to.txt").unwrap();
        let port = Port::default().failing(
            destination.as_str(),
            DavMutationStepError::Locked(DavLockRefusal::TokenNotSubmitted {
                lock_root: DavPath::new("/locked-root/").unwrap(),
                checked: Some(DavPath::new("/to.txt").unwrap()),
            }),
        );
        let outcome = execute_recursive_mutation(
            DavMutationRequest {
                operation: DavMutationOperation::Copy,
                source: DavPath::new("/from.txt").unwrap(),
                source_kind: DavResourceKind::File,
                destination: Some(destination),
                destination_kind: Some(DavResourceKind::File),
                destination_before: Existence::Exists,
                overwrite: DavOverwrite::Allowed,
                depth: DavTreeDepth::Zero,
            },
            &Enumerator::default(),
            &port,
            &DavNeverCancelled,
            limits(1, 1, 1, 0, 1),
        )
        .await;
        let response =
            mutation_outcome_response("/webdav", &outcome, DavMultiStatusLimits::default())
                .unwrap();
        assert_eq!(response.status, StatusCode::LOCKED);
        let DavResponseBody::Bytes(body) = response.body else {
            panic!("locked request failure should contain DAV:error XML");
        };
        let xml = String::from_utf8(body.to_vec()).unwrap();
        assert!(xml.contains("/webdav/locked-root/"), "{xml}");
        assert!(xml.contains("lock-token-submitted"), "{xml}");
    });
}

/// Forge reads the side of a refused step from the resource whose check the lock refused, so a
/// backend that only reports the refusal its lock check returned still gets the side RFC 4918
/// §9.8.5 and §9.9.4 ask for: a MOVE's source and the source's parent (which loses a member,
/// §7.4) are the source side; a COPY changes only its destination (§9.8). The lock's geometry
/// does not decide it: a shared lock can be cleared on one side by the requester's own lock and
/// refuse on the other (§6.2).
#[test]
fn rfc4918_9_9_4_the_side_of_a_refused_step_is_the_one_whose_check_failed() {
    let file = |operation, source: &str, destination: Option<&str>| DavMutationRequest {
        operation,
        source: DavPath::new(source).unwrap(),
        source_kind: DavResourceKind::File,
        destination: destination.map(|destination| DavPath::new(destination).unwrap()),
        destination_kind: None,
        destination_before: Existence::Missing,
        overwrite: DavOverwrite::Allowed,
        depth: DavTreeDepth::Infinity,
    };
    for (case, operation, (source, destination), lock_root, checked, reported) in [
        (
            "MOVE, the source itself",
            DavMutationOperation::Move,
            ("/a/b/c.txt", "/a/d.txt"),
            "/a/",
            "/a/b/c.txt",
            "/a/b/c.txt",
        ),
        (
            "MOVE, the source's parent",
            DavMutationOperation::Move,
            ("/a/b/c.txt", "/a/d.txt"),
            "/a/b/",
            "/a/b/",
            "/a/b/c.txt",
        ),
        (
            "MOVE, the destination's parent, an ancestor of the source",
            DavMutationOperation::Move,
            ("/a/b/c.txt", "/a/d.txt"),
            "/a/",
            "/a/",
            "/a/d.txt",
        ),
        // Bob's shared depth-infinity lock on /a/ is cleared at the source by Alice's own shared
        // lock on /a/b/, and refuses at the destination's parent /a/.
        (
            "MOVE, a shared lock that refuses only at the destination",
            DavMutationOperation::Move,
            ("/a/b/c.txt", "/a/d.txt"),
            "/a/",
            "/a/",
            "/a/d.txt",
        ),
        // A rename within one collection checks that parent for both sides.
        (
            "MOVE, a rename within one collection",
            DavMutationOperation::Move,
            ("/a/x.txt", "/a/y.txt"),
            "/a/",
            "/a/",
            "/a/x.txt",
        ),
        (
            "COPY, a lock that also protects the source",
            DavMutationOperation::Copy,
            ("/a/b/c.txt", "/a/d.txt"),
            "/a/",
            "/a/d.txt",
            "/a/d.txt",
        ),
    ] {
        let port = Port::default().failing(
            destination,
            DavMutationStepError::Locked(token_not_submitted(lock_root, checked)),
        );
        let outcome = run(
            file(operation, source, Some(destination)),
            &Enumerator::default(),
            &port,
        );
        assert_eq!(outcome.failures[0].path().as_str(), reported, "{case}");
    }

    // A DELETE has one resource.
    let port = Port::default().failing(
        "/a/b/c.txt",
        DavMutationStepError::Locked(token_not_submitted("/elsewhere/", "/a/b/")),
    );
    let outcome = run(
        file(DavMutationOperation::Delete, "/a/b/c.txt", None),
        &Enumerator::default(),
        &port,
    );
    assert_eq!(outcome.failures[0].path().as_str(), "/a/b/c.txt");
}

/// A refusal without a checked path (a backend error carrying none) names no side by its path; a
/// MOVE reports it under its destination side instead of fabricating a resource path.
#[test]
fn a_pathless_refusal_reports_a_move_failure_under_the_destination() {
    let file_move = DavMutationRequest {
        operation: DavMutationOperation::Move,
        source: DavPath::new("/from.txt").unwrap(),
        source_kind: DavResourceKind::File,
        destination: Some(DavPath::new("/to.txt").unwrap()),
        destination_kind: None,
        destination_before: Existence::Missing,
        overwrite: DavOverwrite::Allowed,
        depth: DavTreeDepth::Infinity,
    };
    let port = Port::default().failing(
        "/to.txt",
        DavMutationStepError::Locked(DavLockRefusal::NotUsable {
            lock_root: DavPath::root(),
            checked: None,
        }),
    );
    let outcome = run(file_move, &Enumerator::default(), &port);

    assert_eq!(
        outcome.failures,
        [DavMutationFailure::status(
            DavPath::new("/to.txt").unwrap(),
            StatusCode::LOCKED.as_u16(),
        )]
    );
}
