//! COPY: children are matched by name, every child name survives, and a failed directory read
//! prunes only its own subtree.

use super::*;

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

#[test]
fn recursive_copy_rejects_invalid_backend_child_names_before_mutation() {
    futures::executor::block_on(async {
        let enumerator = Enumerator::default()
            .with("/source/", vec![Entry::file("invalid/name")])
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

        assert_eq!(outcome.stop, None);
        assert_eq!(outcome.failures.len(), 1);
        assert_eq!(outcome.failures[0].path().as_str(), "/source/");
        let commands = port.commands();
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].step, DavMutationStepKind::PrepareCollection);
    });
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
