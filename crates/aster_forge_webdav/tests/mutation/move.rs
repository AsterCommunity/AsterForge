//! MOVE: steps run post-order, and a file request is one authoritative step.

#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use super::*;
use aster_forge_utils::http_validators::Existence;

#[test]
fn move_is_postorder_and_copy_never_deletes_source() {
    futures::executor::block_on(async {
        let enumerator = Enumerator::default()
            .with(
                "/source/",
                vec![Entry::collection("nested"), Entry::file("root.txt")],
            )
            .with("/source/nested/", vec![Entry::file("leaf.txt")])
            .with("/destination/", vec![])
            .with("/destination/nested/", vec![]);

        let move_port = Port::default();
        let move_outcome = execute_recursive_mutation(
            request(DavMutationOperation::Move),
            &enumerator,
            &move_port,
            &DavNeverCancelled,
            limits(16, 16, 4, 4, 8),
        )
        .await;
        assert!(move_outcome.is_complete_success());
        let commands = move_port.commands();
        let nested_delete = commands
            .iter()
            .position(|command| {
                command.step == DavMutationStepKind::DeleteCollection
                    && command.source.as_str() == "/source/nested/"
            })
            .unwrap();
        let root_delete = commands
            .iter()
            .position(|command| {
                command.step == DavMutationStepKind::DeleteCollection
                    && command.source.as_str() == "/source/"
            })
            .unwrap();
        assert!(nested_delete < root_delete);

        let copy_port = Port::default();
        let copy_outcome = execute_recursive_mutation(
            request(DavMutationOperation::Copy),
            &enumerator,
            &copy_port,
            &DavNeverCancelled,
            limits(16, 16, 4, 4, 8),
        )
        .await;
        assert!(copy_outcome.is_complete_success());
        assert!(
            copy_port
                .commands()
                .iter()
                .all(|command| command.step != DavMutationStepKind::DeleteCollection)
        );
    });
}

#[test]
fn file_request_uses_one_authoritative_step_and_composes_success() {
    futures::executor::block_on(async {
        let port = Port::default();
        let outcome = execute_recursive_mutation(
            DavMutationRequest {
                operation: DavMutationOperation::Move,
                source: DavPath::new("/from.txt").unwrap(),
                source_kind: DavResourceKind::File,
                destination: Some(DavPath::new("/to.txt").unwrap()),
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
        assert!(outcome.is_complete_success());
        assert_eq!(port.commands().len(), 1);
        assert_eq!(
            mutation_outcome_response("/webdav", &outcome, DavMultiStatusLimits::default())
                .unwrap()
                .status,
            StatusCode::NO_CONTENT
        );
    });
}

/// [RFC 4331 §6](https://www.rfc-editor.org/rfc/rfc4331#section-6) names MOVE: a member whose
/// move would exceed the quota on its source side is reported under its source URL
/// ([RFC 4918 §9.9.4](https://www.rfc-editor.org/rfc/rfc4918#section-9.9.4)) as 507 with
/// `DAV:quota-not-exceeded`, while its siblings move.
#[test]
fn rfc4331_6_a_moved_member_over_quota_is_507_under_its_source_url() {
    futures::executor::block_on(async {
        let enumerator = Enumerator::default()
            .with(
                "/source/",
                vec![Entry::file("big.bin"), Entry::file("small.txt")],
            )
            .with("/destination/", vec![]);
        let port = Port::default().failing(
            "/destination/big.bin",
            DavMutationStepError::from_backend(
                DavMutationTargetRole::Source,
                &DavBackendError::new(DavBackendErrorKind::QuotaExceeded),
            ),
        );

        let outcome = execute_recursive_mutation(
            request(DavMutationOperation::Move),
            &enumerator,
            &port,
            &DavNeverCancelled,
            limits(16, 16, 4, 4, 8),
        )
        .await;

        assert_eq!(outcome.failures.len(), 1);
        assert_eq!(outcome.failures[0].path().as_str(), "/source/big.bin");
        let response =
            mutation_outcome_response("/webdav", &outcome, DavMultiStatusLimits::default())
                .unwrap();
        assert_eq!(response.status, StatusCode::MULTI_STATUS);
        let DavResponseBody::Bytes(body) = response.body else {
            panic!("a partial MOVE answers a buffered 207");
        };
        let xml = String::from_utf8(body.to_vec()).unwrap();
        assert!(xml.contains("/webdav/source/big.bin"), "{xml}");
        assert!(!xml.contains("/webdav/destination/big.bin"), "{xml}");
        assert!(xml.contains("HTTP/1.1 507 Insufficient Storage"), "{xml}");
        assert!(xml.contains("quota-not-exceeded"), "{xml}");
    });
}

/// RFC 4331 §6: a file MOVE refused on its source side for quota is the request's own failure, so
/// the response is the 507 itself with the precondition in its body.
#[test]
fn rfc4331_6_a_move_over_quota_answers_507_with_quota_not_exceeded() {
    futures::executor::block_on(async {
        let port = Port::default().failing(
            "/moved.txt",
            DavMutationStepError::from_backend(
                DavMutationTargetRole::Source,
                &DavBackendError::new(DavBackendErrorKind::QuotaExceeded),
            ),
        );
        let outcome = execute_recursive_mutation(
            DavMutationRequest {
                operation: DavMutationOperation::Move,
                source: DavPath::new("/original.txt").unwrap(),
                source_kind: DavResourceKind::File,
                destination: Some(DavPath::new("/moved.txt").unwrap()),
                destination_kind: None,
                destination_before: Existence::Missing,
                overwrite: DavOverwrite::Allowed,
                depth: DavTreeDepth::Infinity,
            },
            &Enumerator::default(),
            &port,
            &DavNeverCancelled,
            limits(16, 16, 4, 4, 8),
        )
        .await;

        assert_eq!(outcome.failures.len(), 1);
        assert_eq!(outcome.failures[0].path().as_str(), "/original.txt");
        let response =
            mutation_outcome_response("/webdav", &outcome, DavMultiStatusLimits::default())
                .unwrap();
        assert_eq!(response.status, StatusCode::INSUFFICIENT_STORAGE);
        let DavResponseBody::Bytes(body) = response.body else {
            panic!("a 507 with a precondition carries its XML body");
        };
        let xml = String::from_utf8(body.to_vec()).unwrap();
        assert!(xml.contains("<D:quota-not-exceeded/>"), "{xml}");
    });
}
