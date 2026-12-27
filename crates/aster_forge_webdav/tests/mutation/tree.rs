//! The whole-tree attempt: it runs once and first, and only `Declined` continues node by node.

#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use aster_forge_utils::http_validators::Existence;
use aster_forge_webdav::{
    methods::mutation::DavMutationOutcome,
    methods::resource::{DavCopyMoveMethod, DavMutationPlanError, plan_copy_move_request},
    ports::backend::DavLockRefusal,
    wire::headers::Depth,
};

use super::*;

/// What one whole-tree attempt was asked to do.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Attempt {
    method: DavCopyMoveMethod,
    source: String,
    destination: String,
    overwrite: DavOverwrite,
}

/// Answers every tree attempt with `result` and runs per-node steps on `steps`.
struct TreePort {
    result: Result<DavTreeTransferOutcome, DavMutationStepError>,
    attempts: Mutex<Vec<Attempt>>,
    steps: Port,
}

impl TreePort {
    fn answering(result: Result<DavTreeTransferOutcome, DavMutationStepError>) -> Self {
        Self {
            result,
            attempts: Mutex::new(Vec::new()),
            steps: Port::default(),
        }
    }

    fn attempts(&self) -> Vec<Attempt> {
        self.attempts.lock().unwrap().clone()
    }
}

impl DavMutationPort for TreePort {
    fn transfer_tree(
        &self,
        transfer: DavTreeTransfer<'_>,
    ) -> impl Future<Output = Result<DavTreeTransferOutcome, DavMutationStepError>> {
        assert!(
            self.steps.commands().is_empty(),
            "the tree attempt must come before every step"
        );
        self.attempts.lock().unwrap().push(Attempt {
            method: transfer.method,
            source: transfer.source.as_str().to_owned(),
            destination: transfer.destination.as_str().to_owned(),
            overwrite: transfer.overwrite,
        });
        std::future::ready(self.result.clone())
    }

    fn execute(
        &self,
        command: DavMutationCommand,
    ) -> impl Future<Output = Result<(), DavMutationStepError>> {
        self.steps.execute(command)
    }
}

const TRANSFERS: [(DavMutationOperation, DavCopyMoveMethod); 2] = [
    (DavMutationOperation::Copy, DavCopyMoveMethod::Copy),
    (DavMutationOperation::Move, DavCopyMoveMethod::Move),
];

/// A source tree with members, so that a fallback always has steps to run.
fn tree() -> Enumerator {
    Enumerator::default()
        .with(
            "/source/",
            vec![Entry::collection("nested"), Entry::file("a.txt")],
        )
        .with("/source/nested/", vec![Entry::file("b.txt")])
        .with("/to/", vec![Entry::file("old.txt")])
}

/// A file that replaces the collection `/to/`.
fn replacement(operation: DavMutationOperation) -> DavMutationRequest {
    DavMutationRequest {
        operation,
        source: DavPath::new("/from.txt").unwrap(),
        source_kind: DavResourceKind::File,
        destination: Some(DavPath::new("/to/").unwrap()),
        destination_kind: Some(DavResourceKind::Collection),
        destination_before: Existence::Exists,
        overwrite: DavOverwrite::Allowed,
        depth: DavTreeDepth::Infinity,
    }
}

fn run(request: DavMutationRequest, port: &impl DavMutationPort) -> DavMutationOutcome {
    futures::executor::block_on(execute_recursive_mutation(
        request,
        &tree(),
        port,
        &DavNeverCancelled,
        limits(16, 16, 4, 4, 8),
    ))
}

fn status(outcome: &DavMutationOutcome) -> StatusCode {
    mutation_outcome_response("/webdav", outcome, DavMultiStatusLimits::default())
        .unwrap()
        .status
}

/// RFC 4918 §9.8.5 and §9.9.4: the transaction, not the earlier lookup, decides 201 or 204.
#[test]
fn rfc4918_9_9_4_committed_tree_runs_no_step_and_selects_the_status() {
    for (operation, _) in TRANSFERS {
        for (destination_before, expected) in [
            (Existence::Missing, StatusCode::CREATED),
            (Existence::Exists, StatusCode::NO_CONTENT),
        ] {
            for existed_before in [Existence::Missing, Existence::Exists] {
                let port = TreePort::answering(Ok(DavTreeTransferOutcome::Committed {
                    destination_before,
                }));
                let outcome = run(
                    DavMutationRequest {
                        destination_before: existed_before,
                        ..request(operation)
                    },
                    &port,
                );

                assert!(outcome.is_complete_success(), "{outcome:?}");
                assert_eq!(outcome.progress.completed_mutations, 1);
                assert_eq!(status(&outcome), expected);
                assert_eq!(port.attempts().len(), 1);
                assert_eq!(port.steps.commands(), []);
            }
        }
    }
}

/// An error may stand for a commit whose outcome is unknown, so a step after it could apply the
/// transfer twice. Every error shape, operation and kind of request stops here.
#[test]
fn no_step_runs_after_a_failed_tree_attempt() {
    for (operation, _) in TRANSFERS {
        for request in [request(operation), replacement(operation)] {
            let lock_root = DavPath::new("/destination/").unwrap();
            for (error, expected) in [
                (
                    DavMutationStepError::backend(DavMutationTargetRole::Destination),
                    StatusCode::INTERNAL_SERVER_ERROR,
                ),
                (
                    DavMutationStepError::status(DavMutationTargetRole::Destination, 412),
                    StatusCode::PRECONDITION_FAILED,
                ),
                (
                    DavMutationStepError::Locked(DavLockRefusal::TokenNotSubmitted {
                        checked: Some(lock_root.clone()),
                        lock_root,
                    }),
                    StatusCode::LOCKED,
                ),
                (
                    DavMutationStepError::status(DavMutationTargetRole::Source, 404),
                    StatusCode::NOT_FOUND,
                ),
            ] {
                let port = TreePort::answering(Err(error));
                let outcome = run(request.clone(), &port);

                assert_eq!(port.attempts().len(), 1);
                assert_eq!(port.steps.commands(), []);
                assert_eq!(outcome.failures.len(), 1);
                assert_eq!(outcome.progress.completed_mutations, 0);
                assert_eq!(outcome.progress.failures, 1);
                assert_eq!(status(&outcome), expected);
            }
        }
    }
}

/// RFC 4918 §9.8.3: `/source/` into itself is refused by the backend when only the backend knows
/// that `/SOURCE/` is the same collection. The planner, which compares text, lets it pass.
#[test]
fn rfc4918_9_8_3_a_destination_inside_the_source_by_identity_is_403_and_runs_no_step() {
    for (operation, method) in TRANSFERS {
        let destination = DavPath::new("/SOURCE/nested/x/").unwrap();
        let plan = |destination: &DavPath| {
            plan_copy_move_request(
                method,
                Depth::Infinity,
                DavResourceKind::Collection,
                None,
                "/source/",
                destination.as_str(),
                DavOverwrite::Allowed,
            )
        };
        assert!(plan(&destination).is_ok());
        assert_eq!(
            plan(&DavPath::new("/source/nested/x/").unwrap()),
            Err(DavMutationPlanError::Forbidden)
        );

        let refusal = DavMutationStepError::status(DavMutationTargetRole::Destination, 403);
        let port = TreePort::answering(Err(refusal));
        let outcome = run(
            DavMutationRequest {
                destination: Some(destination),
                ..request(operation)
            },
            &port,
        );

        assert_eq!(port.attempts().len(), 1);
        assert_eq!(port.steps.commands(), []);
        assert_eq!(outcome.progress.completed_mutations, 0);
        assert_eq!(status(&outcome), StatusCode::FORBIDDEN);
    }
}

/// RFC 4918 §9.8.3: a `Depth: 0` COPY copies no members, so a collection may go into itself. The
/// backend sees one `PrepareCollection` step and no tree transfer.
#[test]
fn rfc4918_9_8_3_depth_zero_copy_into_the_source_is_one_step() {
    let destination = DavPath::new("/source/x/").unwrap();
    assert!(
        plan_copy_move_request(
            DavCopyMoveMethod::Copy,
            Depth::Zero,
            DavResourceKind::Collection,
            None,
            "/source/",
            destination.as_str(),
            DavOverwrite::Allowed,
        )
        .is_ok()
    );
    let port = TreePort::answering(Ok(DavTreeTransferOutcome::Declined));
    let outcome = run(
        DavMutationRequest {
            destination: Some(destination),
            depth: DavTreeDepth::Zero,
            ..request(DavMutationOperation::Copy)
        },
        &port,
    );

    assert_eq!(port.attempts(), []);
    let steps = port.steps.commands();
    assert_eq!(steps.len(), 1, "{steps:?}");
    assert_eq!(steps[0].step, DavMutationStepKind::PrepareCollection);
    assert_eq!(status(&outcome), StatusCode::CREATED);
}

/// A declined tree runs exactly the steps, and reports exactly the result, of the per-node
/// execution, including its partial failures.
#[test]
fn declined_tree_continues_node_by_node() {
    let lock_root = DavPath::new("/source/a.txt").unwrap();
    for (operation, _) in TRANSFERS {
        for request in [request(operation), replacement(operation)] {
            let error = DavMutationStepError::Locked(DavLockRefusal::TokenNotSubmitted {
                lock_root: lock_root.clone(),
                checked: Some(lock_root.clone()),
            });
            let port = TreePort {
                steps: Port::default().failing("/destination/a.txt", error.clone()),
                ..TreePort::answering(Ok(DavTreeTransferOutcome::Declined))
            };
            let outcome = run(request.clone(), &port);

            assert_eq!(port.attempts().len(), 1);
            let steps = port.steps.commands();
            assert!(steps.len() > 1, "{steps:?}");
            let plain = Port::default().failing("/destination/a.txt", error);
            assert_eq!(outcome, run(request, &plain));
            assert_eq!(steps, plain.commands());
        }
    }
}

#[test]
fn tree_attempt_carries_the_request() {
    for (operation, method) in TRANSFERS {
        for overwrite in [DavOverwrite::Forbidden, DavOverwrite::Allowed] {
            let port = TreePort::answering(Ok(DavTreeTransferOutcome::Declined));
            run(
                DavMutationRequest {
                    overwrite,
                    ..request(operation)
                },
                &port,
            );
            assert_eq!(
                port.attempts(),
                [Attempt {
                    method,
                    source: "/source/".to_owned(),
                    destination: "/destination/".to_owned(),
                    overwrite,
                }]
            );
        }

        // RFC 4918 §9.8.4: the file goes to the member's non-collection path.
        let port = TreePort::answering(Ok(DavTreeTransferOutcome::Declined));
        run(replacement(operation), &port);
        assert_eq!(
            port.attempts(),
            [Attempt {
                method,
                source: "/from.txt".to_owned(),
                destination: "/to".to_owned(),
                overwrite: DavOverwrite::Allowed,
            }]
        );
    }
}

/// DELETE, a `Depth: 0` COPY and a file onto a file or an unmapped URL involve no tree transfer.
#[test]
fn requests_without_a_tree_transfer_go_straight_to_their_steps() {
    let depth_zero = DavMutationRequest {
        depth: DavTreeDepth::Zero,
        ..request(DavMutationOperation::Copy)
    };
    let file = |destination_kind| DavMutationRequest {
        destination: Some(DavPath::new("/to.txt").unwrap()),
        destination_kind,
        ..replacement(DavMutationOperation::Move)
    };
    for request in [
        request(DavMutationOperation::Delete),
        depth_zero,
        file(None),
        file(Some(DavResourceKind::File)),
    ] {
        let port = TreePort::answering(Ok(DavTreeTransferOutcome::Declined));
        let outcome = run(request, &port);

        assert!(outcome.is_complete_success(), "{outcome:?}");
        assert_eq!(port.attempts(), []);
        assert_ne!(port.steps.commands(), []);
    }
}

#[test]
fn cancellation_before_the_tree_attempt_changes_nothing() {
    let cancellation = DavCancellationToken::new();
    cancellation.cancel();
    let port = TreePort::answering(Ok(DavTreeTransferOutcome::Committed {
        destination_before: Existence::Missing,
    }));
    let outcome = futures::executor::block_on(execute_recursive_mutation(
        request(DavMutationOperation::Move),
        &tree(),
        &port,
        &cancellation,
        limits(16, 16, 4, 4, 8),
    ));

    assert_eq!(outcome.stop, Some(DavMutationStop::Cancelled));
    assert_eq!(status(&outcome), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(port.attempts(), []);
    assert_eq!(port.steps.commands(), []);
}

/// The limits bound what the executor enumerates, and a tree transfer enumerates nothing.
#[test]
fn committed_tree_is_not_bound_by_the_traversal_limits() {
    let port = TreePort::answering(Ok(DavTreeTransferOutcome::Committed {
        destination_before: Existence::Missing,
    }));
    let outcome = futures::executor::block_on(execute_recursive_mutation(
        request(DavMutationOperation::Move),
        &tree(),
        &port,
        &DavNeverCancelled,
        limits(1, 1, 1, 0, 1),
    ));

    assert!(outcome.is_complete_success(), "{outcome:?}");
}

/// RFC 4918 §9.8.4: every step knows about `Overwrite: F`, and no member that another request put
/// into the new destination meanwhile is read or deleted.
#[test]
fn rfc4918_9_8_4_steps_carry_overwrite_and_delete_nothing_without_it() {
    let enumerator = Enumerator::default()
        .with("/source/", vec![Entry::file("a.txt")])
        .with(
            "/destination/",
            vec![Entry::collection("a.txt"), Entry::file("foreign.txt")],
        );
    for (operation, _) in TRANSFERS {
        for overwrite in [DavOverwrite::Forbidden, DavOverwrite::Allowed] {
            let port = Port::default();
            let outcome = futures::executor::block_on(execute_recursive_mutation(
                DavMutationRequest {
                    overwrite,
                    ..request(operation)
                },
                &enumerator,
                &port,
                &DavNeverCancelled,
                limits(16, 16, 4, 4, 8),
            ));

            assert!(outcome.is_complete_success(), "{outcome:?}");
            let commands = port.commands();
            assert!(
                commands
                    .iter()
                    .all(|command| command.overwrite == overwrite)
            );
            let deletes_in_destination = commands
                .iter()
                .filter(|command| {
                    command.destination.is_none()
                        && command.source.as_str().starts_with("/destination/")
                })
                .count();
            assert_eq!(
                deletes_in_destination,
                if overwrite == DavOverwrite::Allowed {
                    2
                } else {
                    0
                }
            );
        }
    }
}

/// A destination that appears after the tree transfer declined stops the fallback with 412.
#[test]
fn rfc4918_9_8_4_a_destination_created_after_the_decline_is_not_replaced() {
    let port = TreePort {
        steps: Port::default().failing(
            "/destination/",
            DavMutationStepError::status(DavMutationTargetRole::Destination, 412),
        ),
        ..TreePort::answering(Ok(DavTreeTransferOutcome::Declined))
    };
    let outcome = run(
        DavMutationRequest {
            overwrite: DavOverwrite::Forbidden,
            ..request(DavMutationOperation::Copy)
        },
        &port,
    );

    assert_eq!(port.steps.commands().len(), 1);
    assert_eq!(status(&outcome), StatusCode::PRECONDITION_FAILED);
}

/// RFC 4918 §9.8.4 and §9.9.3: replacing a destination that contains the source would delete the
/// source first. Nothing runs, whatever the kinds and `Overwrite`.
#[test]
fn rfc4918_9_9_3_a_destination_containing_the_source_is_refused() {
    for (operation, _) in TRANSFERS {
        for source_kind in [DavResourceKind::File, DavResourceKind::Collection] {
            for destination in ["/a/", "/a", "/a/b/", "/"] {
                for overwrite in [DavOverwrite::Forbidden, DavOverwrite::Allowed] {
                    let port = TreePort::answering(Ok(DavTreeTransferOutcome::Committed {
                        destination_before: Existence::Exists,
                    }));
                    let outcome = run(
                        DavMutationRequest {
                            source: DavPath::new("/a/b/x").unwrap(),
                            source_kind,
                            destination: Some(DavPath::new(destination).unwrap()),
                            overwrite,
                            ..replacement(operation)
                        },
                        &port,
                    );

                    assert_eq!(status(&outcome), StatusCode::FORBIDDEN, "{destination}");
                    assert_eq!(port.attempts(), []);
                    assert_eq!(port.steps.commands(), []);
                }
            }
        }
    }
}

/// RFC 4918 §9.8.4: the executor itself protects an existing destination from `Overwrite: F`.
#[test]
fn rfc4918_9_8_4_overwrite_f_with_an_existing_destination_runs_nothing() {
    for (operation, _) in TRANSFERS {
        let existed = DavMutationRequest {
            destination_before: Existence::Exists,
            ..request(operation)
        };
        for request in [replacement(operation), existed] {
            let port = TreePort::answering(Ok(DavTreeTransferOutcome::Declined));
            let outcome = run(
                DavMutationRequest {
                    overwrite: DavOverwrite::Forbidden,
                    ..request
                },
                &port,
            );

            assert_eq!(status(&outcome), StatusCode::PRECONDITION_FAILED);
            assert_eq!(port.attempts(), []);
            assert_eq!(port.steps.commands(), []);
        }
    }
}

/// RFC 4918 §9.6.1 and §9.9.2: a member that appears while its collection is processed makes the
/// removal of that collection fail with 409. Its ancestors stay, siblings still go, and the 207
/// names the collection.
#[test]
fn rfc4918_9_6_1_a_collection_that_is_no_longer_empty_stays_with_its_ancestors() {
    for operation in [DavMutationOperation::Delete, DavMutationOperation::Move] {
        let nested = DavPath::new("/source/nested/").unwrap();
        let port = Port::default().failing(
            "/source/nested/",
            DavMutationStepError::status(DavMutationTargetRole::Source, 409),
        );
        let outcome = run(request(operation), &port);

        assert_eq!(
            outcome.failures,
            [aster_forge_webdav::methods::resource::DavMutationFailure::status(nested, 409)]
        );
        let commands = port.commands();
        let removed = commands
            .iter()
            .filter(|command| command.step == DavMutationStepKind::DeleteCollection)
            .map(|command| command.source.as_str())
            .collect::<Vec<_>>();
        assert_eq!(removed, ["/source/nested/"], "the root must not be removed");
        for member in ["/source/nested/b.txt", "/source/a.txt"] {
            assert!(
                commands
                    .iter()
                    .any(|command| command.source.as_str() == member)
            );
        }
        let response =
            mutation_outcome_response("/webdav", &outcome, DavMultiStatusLimits::default())
                .unwrap();
        assert_eq!(response.status, StatusCode::MULTI_STATUS);
        let DavResponseBody::Bytes(body) = response.body else {
            panic!("a Multi-Status body");
        };
        let body = String::from_utf8(body.to_vec()).unwrap();
        assert!(
            body.contains("<D:href>/webdav/source/nested/</D:href>"),
            "{body}"
        );
        assert!(body.contains("409"), "{body}");
        assert_eq!(body.matches("<D:response>").count(), 1, "{body}");
    }
}

/// RFC 4918 §16: a member's 423 names the lock root, or asks for no token if it was submitted.
#[test]
fn rfc4918_16_member_lock_failures_ask_only_for_missing_tokens() {
    let lock_root = || DavPath::new("/destination/").unwrap();
    for (refusal, asks) in [
        (
            DavLockRefusal::TokenNotSubmitted {
                lock_root: lock_root(),
                checked: Some(DavPath::new("/destination/nested/b.txt").unwrap()),
            },
            true,
        ),
        (
            DavLockRefusal::NotUsable {
                lock_root: lock_root(),
                checked: Some(DavPath::new("/destination/nested/b.txt").unwrap()),
            },
            false,
        ),
    ] {
        let port = Port::default().failing(
            "/destination/nested/b.txt",
            DavMutationStepError::Locked(refusal),
        );
        let outcome = run(request(DavMutationOperation::Move), &port);
        let response =
            mutation_outcome_response("/webdav", &outcome, DavMultiStatusLimits::default())
                .unwrap();
        let DavResponseBody::Bytes(body) = response.body else {
            panic!("a Multi-Status body");
        };
        let body = String::from_utf8(body.to_vec()).unwrap();
        assert!(body.contains("423"), "{body}");
        assert_eq!(body.contains("lock-token-submitted"), asks, "{body}");
        assert_eq!(
            body.contains("<D:href>/webdav/destination/</D:href>"),
            asks,
            "{body}"
        );
    }
}
