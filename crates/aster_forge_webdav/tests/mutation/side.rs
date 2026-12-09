//! Which URL a failure is reported under: the side of the step it names.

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

fn token_not_submitted(lock_root: &str) -> DavLockRefusal {
    DavLockRefusal::TokenNotSubmitted {
        lock_root: DavPath::new(lock_root).unwrap(),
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
/// URL.
#[test]
fn rfc4918_9_9_4_a_locked_member_is_reported_under_the_url_of_its_side() {
    for (role, reported, other) in [
        (
            DavMutationTargetRole::Source,
            "/source/nested/b.txt",
            "/destination/nested/b.txt",
        ),
        (
            DavMutationTargetRole::Destination,
            "/destination/nested/b.txt",
            "/source/nested/b.txt",
        ),
    ] {
        let port = Port::default().failing(
            "/destination/nested/b.txt",
            DavMutationStepError::locked(role, token_not_submitted("/source/nested/")),
        );
        let outcome = run(request(DavMutationOperation::Move), &tree(), &port);

        assert_eq!(
            outcome.failures,
            [DavMutationFailure::locked(
                DavPath::new(reported).unwrap(),
                DavPath::new("/source/nested/").unwrap(),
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
        destination_existed: false,
        overwrite: DavOverwrite::Allowed,
        depth: DavTreeDepth::Infinity,
    };
    for (role, path) in [
        (DavMutationTargetRole::Source, "/from.txt"),
        (DavMutationTargetRole::Destination, "/to.txt"),
    ] {
        let port = Port::default().failing(
            "/to.txt",
            DavMutationStepError::locked(role, token_not_submitted("/")),
        );
        let outcome = run(file_move.clone(), &Enumerator::default(), &port);

        assert_eq!(outcome.failures[0].path().as_str(), path);
        let (status, body) = response(&outcome);
        assert_eq!(status, StatusCode::LOCKED, "{body}");
        assert!(body.contains("lock-token-submitted"), "{body}");
        assert!(body.contains("<D:href>/webdav/</D:href>"), "{body}");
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
        destination_existed: true,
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
        for (role, reported) in [
            (DavMutationTargetRole::Source, source),
            (DavMutationTargetRole::Destination, destination),
        ] {
            let port = Failing(DavMutationStepError::locked(role, token_not_submitted("/")));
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
            DavMutationStepError::locked(
                DavMutationTargetRole::Destination,
                DavLockRefusal::TokenNotSubmitted {
                    lock_root: DavPath::new("/locked-root/").unwrap(),
                },
            ),
        );
        let outcome = execute_recursive_mutation(
            DavMutationRequest {
                operation: DavMutationOperation::Copy,
                source: DavPath::new("/from.txt").unwrap(),
                source_kind: DavResourceKind::File,
                destination: Some(destination),
                destination_kind: Some(DavResourceKind::File),
                destination_existed: true,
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
