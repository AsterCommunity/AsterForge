//! DELETE: a failed collection is pruned with its subtree; its siblings and ancestors continue.

#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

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
            DavMutationStepError::Locked(DavLockRefusal::TokenNotSubmitted {
                lock_root: DavPath::new("/source/failed/").unwrap(),
                checked: Some(locked_path.clone()),
            }),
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

/// The walk names each collection it lists once, through `collection_at`, and pages it by that
/// name: never one resolution per page.
#[test]
fn delete_names_each_collection_once_however_many_pages_it_has() {
    futures::executor::block_on(async {
        let members = (0..7)
            .map(|index| Entry::file(&format!("member-{index}.txt")))
            .collect::<Vec<_>>();
        let enumerator = Enumerator::default()
            .with(
                "/source/",
                vec![Entry::collection("big"), Entry::file("a.txt")],
            )
            .with("/source/big/", members);
        let port = Port::default();

        let outcome = execute_recursive_mutation(
            request(DavMutationOperation::Delete),
            &enumerator,
            &port,
            &DavNeverCancelled,
            limits_with_pages(64, 64, 4, 4, 16, 2, 64),
        )
        .await;

        assert_eq!(outcome.stop, None);
        assert_eq!(outcome.failures.len(), 0);
        assert_eq!(enumerator.named(), ["/source/", "/source/big/"]);
        // One page of `/source/`, four of `/source/big/` (2 + 2 + 2 + 1).
        assert_eq!(enumerator.pages(), [0, 1, 1, 1, 1]);
    });
}

/// [RFC 4918 §11.5](https://www.rfc-editor.org/rfc/rfc4918#section-11.5): a collection whose
/// listing hits a server limit that is neither quota nor disk (a walk limit in the product's
/// store) appears in the 207 as a plain 507 under its href, while its siblings are deleted.
#[test]
fn rfc4918_11_5_a_listing_over_a_storage_limit_is_a_plain_507() {
    futures::executor::block_on(async {
        let enumerator = Enumerator::default()
            .with(
                "/source/",
                vec![Entry::collection("deep"), Entry::file("sibling.txt")],
            )
            .refusing("/source/deep/", DavBackendErrorKind::StorageLimit);
        let port = Port::default();
        let outcome = execute_recursive_mutation(
            request(DavMutationOperation::Delete),
            &enumerator,
            &port,
            &DavNeverCancelled,
            limits(16, 16, 4, 4, 8),
        )
        .await;

        assert_eq!(outcome.failures.len(), 1);
        assert_eq!(outcome.failures[0].path().as_str(), "/source/deep/");
        assert_eq!(outcome.failures[0].status_code(), 507);
        let response =
            mutation_outcome_response("/webdav", &outcome, DavMultiStatusLimits::default())
                .unwrap();
        assert_eq!(response.status, StatusCode::MULTI_STATUS);
        let DavResponseBody::Bytes(body) = response.body else {
            panic!("a partial DELETE answers a buffered 207");
        };
        let xml = String::from_utf8(body.to_vec()).unwrap();
        assert!(xml.contains("/webdav/source/deep/"), "{xml}");
        assert!(port.commands().iter().any(|command| {
            command.step == DavMutationStepKind::DeleteFile
                && command.source.as_str() == "/source/sibling.txt"
        }));
        assert!(xml.contains("HTTP/1.1 507 Insufficient Storage"), "{xml}");
        assert!(!xml.contains("quota-not-exceeded"), "{xml}");
        assert!(!xml.contains("sufficient-disk-space"), "{xml}");
    });
}
