//! DELETE: a failed collection is pruned with its subtree; its siblings and ancestors continue.

use super::*;

#[test]
fn directory_backend_failure_prunes_delete_subtree_and_preserves_ancestors() {
    futures::executor::block_on(async {
        let enumerator = Enumerator::default()
            .with(
                "/source/",
                vec![Entry::collection("failed"), Entry::file("sibling.txt")],
            )
            .failing("/source/failed/");
        let port = Port::default();

        let outcome = execute_recursive_mutation(
            request(DavMutationOperation::Delete),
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
            command.step == DavMutationStepKind::DeleteFile
                && command.source.as_str() == "/source/sibling.txt"
        }));
        assert!(!commands.iter().any(|command| {
            command.step == DavMutationStepKind::DeleteCollection
                && matches!(command.source.as_str(), "/source/failed/" | "/source/")
        }));
    });
}

#[test]
fn delete_prunes_failed_collection_and_continues_sibling() {
    futures::executor::block_on(async {
        let enumerator = Enumerator::default()
            .with(
                "/source/",
                vec![Entry::collection("failed"), Entry::file("sibling.txt")],
            )
            .with("/source/failed/", vec![Entry::file("locked.txt")]);
        let locked_path = DavPath::new("/source/failed/locked.txt").unwrap();
        let port = Port::default().failing(
            locked_path.as_str(),
            DavMutationStepError::locked(
                DavMutationTargetRole::Source,
                DavLockRefusal::TokenNotSubmitted {
                    lock_root: DavPath::new("/source/failed/").unwrap(),
                },
            ),
        );

        let outcome = execute_recursive_mutation(
            request(DavMutationOperation::Delete),
            &enumerator,
            &port,
            &DavNeverCancelled,
            limits(16, 16, 4, 4, 8),
        )
        .await;

        assert_eq!(outcome.failures.len(), 1);
        let commands = port.commands();
        assert!(commands.iter().any(|command| {
            command.step == DavMutationStepKind::DeleteFile
                && command.source.as_str() == "/source/sibling.txt"
        }));
        assert!(!commands.iter().any(|command| {
            command.step == DavMutationStepKind::DeleteCollection
                && matches!(command.source.as_str(), "/source/failed/" | "/source/")
        }));

        let response =
            mutation_outcome_response("/webdav", &outcome, DavMultiStatusLimits::default())
                .unwrap();
        assert_eq!(response.status, StatusCode::MULTI_STATUS);
        let DavResponseBody::Bytes(body) = response.body else {
            panic!("partial mutation should return a buffered test response");
        };
        let xml = String::from_utf8(body.to_vec()).unwrap();
        assert!(xml.contains("/webdav/source/failed/locked.txt"), "{xml}");
        assert!(xml.contains("/webdav/source/failed/"), "{xml}");
    });
}
