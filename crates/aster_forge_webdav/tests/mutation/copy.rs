//! COPY: children are matched by name, every child name survives, and a failed directory read
//! prunes only its own subtree.

#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use super::*;
use aster_forge_utils::http_validators::Existence;

#[test]
fn directory_backend_failure_prunes_copy_subtree_and_continues_sibling() {
    futures::executor::block_on(async {
        let enumerator = Enumerator::default()
            .with(
                "/source/",
                vec![Entry::collection("failed"), Entry::file("sibling.txt")],
            )
            .with("/destination/", vec![])
            .with("/destination/failed/", vec![])
            .failing("/source/failed/");
        let port = Port::default();

        let outcome = execute_recursive_mutation(
            request(DavMutationOperation::Copy),
            &enumerator,
            &port,
            &DavNeverCancelled,
            limits(16, 16, 4, 4, 8),
        )
        .await;

        assert_eq!(outcome.stop, None);
        assert_eq!(outcome.failures.len(), 1);
        assert_eq!(outcome.failures[0].path().as_str(), "/source/failed/");
        let commands = port.commands();
        assert!(commands.iter().any(|command| {
            command.step == DavMutationStepKind::CopyFile
                && command.source.as_str() == "/source/sibling.txt"
        }));
        assert!(!commands.iter().any(|command| {
            command.step == DavMutationStepKind::CopyFile
                && command.source.as_str().starts_with("/source/failed/")
        }));
    });
}

#[test]
fn copy_matches_source_and_destination_children_by_name_not_backend_cursor_key() {
    futures::executor::block_on(async {
        let enumerator = Enumerator::default()
            .with(
                "/source/",
                vec![Entry::collection("subcoll").with_stable_key(&[0, 1])],
            )
            .with(
                "/destination/",
                vec![Entry::collection("subcoll").with_stable_key(&[0, 9])],
            )
            .with("/source/subcoll/", vec![])
            .with("/destination/subcoll/", vec![]);
        let port = Port::default();

        let outcome = execute_recursive_mutation(
            request(DavMutationOperation::Copy),
            &enumerator,
            &port,
            &DavNeverCancelled,
            limits(16, 16, 4, 4, 8),
        )
        .await;

        assert!(outcome.is_complete_success());
        let commands = port.commands();
        assert!(commands.iter().any(|command| {
            command.step == DavMutationStepKind::PrepareCollection
                && command.source.as_str() == "/source/subcoll/"
                && command
                    .destination
                    .as_ref()
                    .is_some_and(|path| path.as_str() == "/destination/subcoll/")
        }));
        assert!(!commands.iter().any(|command| {
            command.step == DavMutationStepKind::DeleteCollection
                && command.source.as_str() == "/destination/subcoll/"
        }));
    });
}

#[test]
fn recursive_copy_preserves_decoded_literal_percent_child_names() {
    futures::executor::block_on(async {
        let names = ["%", "%FF", "%2F", "%5C", "%2E%2E"];
        let enumerator = Enumerator::default()
            .with(
                "/source/",
                names.iter().map(|name| Entry::file(name)).collect(),
            )
            .with("/destination/", vec![]);
        let port = Port::default();

        let outcome = execute_recursive_mutation(
            request(DavMutationOperation::Copy),
            &enumerator,
            &port,
            &DavNeverCancelled,
            limits(16, 16, 4, 4, 8),
        )
        .await;

        assert!(outcome.is_complete_success());
        let commands = port.commands();
        for name in names {
            let source = format!("/source/{name}");
            let destination = format!("/destination/{name}");
            assert!(commands.iter().any(|command| {
                command.step == DavMutationStepKind::CopyFile
                    && command.source.as_str() == source
                    && command
                        .destination
                        .as_ref()
                        .is_some_and(|path| path.as_str() == destination)
            }));
        }
    });
}

#[test]
fn copy_merges_source_and_destination_children_across_all_name_orderings() {
    futures::executor::block_on(async {
        let enumerator = Enumerator::default()
            .with(
                "/source/",
                vec![Entry::file("alpha.txt"), Entry::file("shared.txt")],
            )
            .with(
                "/destination/",
                vec![Entry::file("shared.txt"), Entry::file("stale.txt")],
            );
        let port = Port::default();

        let outcome = execute_recursive_mutation(
            request(DavMutationOperation::Copy),
            &enumerator,
            &port,
            &DavNeverCancelled,
            limits(16, 16, 4, 4, 8),
        )
        .await;

        assert!(outcome.is_complete_success());
        let commands = port.commands();
        assert!(commands.iter().any(|command| {
            command.step == DavMutationStepKind::CopyFile
                && command.source.as_str() == "/source/alpha.txt"
                && command
                    .destination
                    .as_ref()
                    .is_some_and(|path| path.as_str() == "/destination/alpha.txt")
        }));
        assert!(commands.iter().any(|command| {
            command.step == DavMutationStepKind::CopyFile
                && command.source.as_str() == "/source/shared.txt"
                && command
                    .destination
                    .as_ref()
                    .is_some_and(|path| path.as_str() == "/destination/shared.txt")
        }));
        assert!(commands.iter().any(|command| {
            command.step == DavMutationStepKind::DeleteFile
                && command.source.as_str() == "/destination/stale.txt"
        }));
    });
}

/// A member name no path accepts fails its collection with 500 before anything is copied, and
/// the log names the rule, never the name or the collection. Other tests in this process may have
/// used the hourly WARN already, so any WARN or DEBUG line counts.
#[test]
fn recursive_copy_rejects_invalid_backend_child_names_before_mutation() {
    for name in ["invalid/name", ".."] {
        let logs = aster_forge_logging::test_support::CapturedLogs::new();
        let enumerator = Enumerator::default()
            .with("/source/", vec![Entry::file(name)])
            .with("/destination/", vec![]);
        let port = Port::default();

        let outcome = logs.capture(|| {
            futures::executor::block_on(execute_recursive_mutation(
                request(DavMutationOperation::Copy),
                &enumerator,
                &port,
                &DavNeverCancelled,
                limits(16, 16, 4, 4, 8),
            ))
        });

        assert_eq!(outcome.stop, None, "{name}");
        assert_eq!(outcome.failures.len(), 1, "{name}");
        assert_eq!(outcome.failures[0].path().as_str(), "/source/");
        assert_eq!(outcome.failures[0].status_code(), 500);
        let commands = port.commands();
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].step, DavMutationStepKind::PrepareCollection);

        let text = logs.text();
        let reported = text
            .lines()
            .filter(|line| line.starts_with("WARN ") || line.starts_with("DEBUG "))
            .filter(|line| line.contains("invalid WebDAV child name"))
            .count();
        assert!(reported >= 1, "{text}");
        assert!(!text.contains(name), "{text}");
        assert!(!text.contains("/source"), "{text}");
    }
}

#[test]
fn depth_zero_collection_only_prepares_destination() {
    futures::executor::block_on(async {
        let enumerator = Enumerator::default().with("/source/", vec![Entry::file("ignored")]);
        let port = Port::default();
        let mut request = request(DavMutationOperation::Copy);
        request.depth = DavTreeDepth::Zero;
        let outcome = execute_recursive_mutation(
            request,
            &enumerator,
            &port,
            &DavNeverCancelled,
            limits(1, 1, 1, 0, 1),
        )
        .await;

        assert!(outcome.is_complete_success());
        assert_eq!(port.commands().len(), 1);
        assert_eq!(
            port.commands()[0].step,
            DavMutationStepKind::PrepareCollection
        );
    });
}

/// [RFC 4331 §6](https://www.rfc-editor.org/rfc/rfc4331#section-6): a COPY that "fails because it
/// would exceed their quota" is 507 with `DAV:quota-not-exceeded`, in the 207 entry of the member
/// that failed while its siblings are copied.
#[test]
fn rfc4331_6_a_member_over_quota_is_507_with_quota_not_exceeded() {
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
                DavMutationTargetRole::Destination,
                &DavBackendError::new(DavBackendErrorKind::QuotaExceeded),
            ),
        );

        let outcome = execute_recursive_mutation(
            request(DavMutationOperation::Copy),
            &enumerator,
            &port,
            &DavNeverCancelled,
            limits(16, 16, 4, 4, 8),
        )
        .await;

        assert_eq!(outcome.failures.len(), 1);
        assert_eq!(outcome.failures[0].status_code(), 507);
        let response =
            mutation_outcome_response("/webdav", &outcome, DavMultiStatusLimits::default())
                .unwrap();
        assert_eq!(response.status, StatusCode::MULTI_STATUS);
        let DavResponseBody::Bytes(body) = response.body else {
            panic!("a partial COPY answers a buffered 207");
        };
        let xml = String::from_utf8(body.to_vec()).unwrap();
        assert!(xml.contains("/webdav/destination/big.bin"), "{xml}");
        assert!(xml.contains("HTTP/1.1 507 Insufficient Storage"), "{xml}");
        assert!(xml.contains("quota-not-exceeded"), "{xml}");
    });
}

/// RFC 4331 §6: when the request's own resource is over quota, the response is the 507 itself,
/// with the precondition in its body.
#[test]
fn rfc4331_6_a_copy_over_quota_answers_507_with_quota_not_exceeded() {
    futures::executor::block_on(async {
        let enumerator = Enumerator::default();
        let port = Port::default().failing(
            "/copy.txt",
            DavMutationStepError::from_backend(
                DavMutationTargetRole::Destination,
                &DavBackendError::new(DavBackendErrorKind::QuotaExceeded),
            ),
        );
        let outcome = execute_recursive_mutation(
            DavMutationRequest {
                operation: DavMutationOperation::Copy,
                source: DavPath::new("/original.txt").unwrap(),
                source_kind: DavResourceKind::File,
                destination: Some(DavPath::new("/copy.txt").unwrap()),
                destination_kind: None,
                destination_before: Existence::Missing,
                overwrite: DavOverwrite::Allowed,
                depth: DavTreeDepth::Infinity,
            },
            &enumerator,
            &port,
            &DavNeverCancelled,
            limits(16, 16, 4, 4, 8),
        )
        .await;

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

/// RFC 4331 §6: a quota refusal the enumerator reports while listing a member collection keeps its
/// precondition in that member's 207 entry, as a refused step does.
#[test]
fn rfc4331_6_a_listing_over_quota_keeps_quota_not_exceeded() {
    futures::executor::block_on(async {
        let enumerator = Enumerator::default()
            .with(
                "/source/",
                vec![Entry::collection("full"), Entry::file("small.txt")],
            )
            .with("/destination/", vec![])
            .refusing("/source/full/", DavBackendErrorKind::QuotaExceeded);

        let outcome = execute_recursive_mutation(
            request(DavMutationOperation::Copy),
            &enumerator,
            &Port::default(),
            &DavNeverCancelled,
            limits(16, 16, 4, 4, 8),
        )
        .await;

        assert_eq!(outcome.failures.len(), 1);
        assert_eq!(outcome.failures[0].path().as_str(), "/source/full/");
        let response =
            mutation_outcome_response("/webdav", &outcome, DavMultiStatusLimits::default())
                .unwrap();
        assert_eq!(response.status, StatusCode::MULTI_STATUS);
        let DavResponseBody::Bytes(body) = response.body else {
            panic!("a partial COPY answers a buffered 207");
        };
        let xml = String::from_utf8(body.to_vec()).unwrap();
        assert!(xml.contains("/webdav/source/full/"), "{xml}");
        assert!(xml.contains("HTTP/1.1 507 Insufficient Storage"), "{xml}");
        assert!(xml.contains("quota-not-exceeded"), "{xml}");
    });
}

/// [RFC 4918 §11.5](https://www.rfc-editor.org/rfc/rfc4918#section-11.5): a member refused by a
/// server limit that is neither quota nor disk appears in the 207 as a plain 507 under its href,
/// with no RFC 4331 precondition.
#[test]
fn rfc4918_11_5_a_member_over_a_storage_limit_is_a_plain_507() {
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
                DavMutationTargetRole::Destination,
                &DavBackendError::new(DavBackendErrorKind::StorageLimit),
            ),
        );
        let outcome = execute_recursive_mutation(
            request(DavMutationOperation::Copy),
            &enumerator,
            &port,
            &DavNeverCancelled,
            limits(16, 16, 4, 4, 8),
        )
        .await;

        assert_eq!(outcome.failures.len(), 1);
        assert_eq!(outcome.failures[0].status_code(), 507);
        let response =
            mutation_outcome_response("/webdav", &outcome, DavMultiStatusLimits::default())
                .unwrap();
        assert_eq!(response.status, StatusCode::MULTI_STATUS);
        let DavResponseBody::Bytes(body) = response.body else {
            panic!("a partial COPY answers a buffered 207");
        };
        let xml = String::from_utf8(body.to_vec()).unwrap();
        assert!(xml.contains("/webdav/destination/big.bin"), "{xml}");
        assert!(xml.contains("HTTP/1.1 507 Insufficient Storage"), "{xml}");
        assert!(!xml.contains("quota-not-exceeded"), "{xml}");
        assert!(!xml.contains("sufficient-disk-space"), "{xml}");
    });
}
