//! MOVE: steps run post-order, and a file request is one authoritative step.

use super::*;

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
