//! Executor limits (directory entries, pages, traversal, failures) accept the exact budget and
//! stop one past it, keeping typed partial progress. The tests use DELETE as the vehicle.

use super::*;

#[test]
fn directory_entry_limit_accepts_exact_and_stops_at_plus_one() {
    futures::executor::block_on(async {
        let exact =
            Enumerator::default().with("/source/", vec![Entry::file("a"), Entry::file("b")]);
        let exact_outcome = execute_recursive_mutation(
            request(DavMutationOperation::Delete),
            &exact,
            &Port::default(),
            &DavNeverCancelled,
            limits(8, 8, 2, 2, 2),
        )
        .await;
        assert!(exact_outcome.is_complete_success());

        let plus_one = Enumerator::default().with(
            "/source/",
            vec![Entry::file("a"), Entry::file("b"), Entry::file("c")],
        );
        let outcome = execute_recursive_mutation(
            request(DavMutationOperation::Delete),
            &plus_one,
            &Port::default(),
            &DavNeverCancelled,
            limits(8, 8, 2, 2, 2),
        )
        .await;
        assert_eq!(outcome.stop, Some(DavMutationStop::InsufficientStorage));
        assert_eq!(outcome.progress.completed_mutations, 0);
    });
}

#[test]
fn failure_and_cancellation_boundaries_keep_typed_partial_progress() {
    futures::executor::block_on(async {
        let enumerator =
            Enumerator::default().with("/source/", vec![Entry::file("a"), Entry::file("b")]);
        let port = Port::default()
            .failing(
                "/source/a",
                DavMutationStepError::backend(DavMutationTargetRole::Source),
            )
            .failing(
                "/source/b",
                DavMutationStepError::backend(DavMutationTargetRole::Source),
            );
        let failure_outcome = execute_recursive_mutation(
            request(DavMutationOperation::Delete),
            &enumerator,
            &port,
            &DavNeverCancelled,
            limits(8, 8, 1, 2, 2),
        )
        .await;
        assert_eq!(failure_outcome.failures.len(), 1);
        assert_eq!(
            failure_outcome.stop,
            Some(DavMutationStop::InsufficientStorage)
        );

        let cancellation = DavCancellationToken::new();
        let cancelling_port = Port::cancelling(cancellation.clone(), 1);
        let cancellation_outcome = execute_recursive_mutation(
            request(DavMutationOperation::Delete),
            &enumerator,
            &cancelling_port,
            &cancellation,
            limits(8, 8, 2, 2, 2),
        )
        .await;
        assert_eq!(cancellation_outcome.stop, Some(DavMutationStop::Cancelled));
        assert_eq!(cancellation_outcome.progress.completed_mutations, 1);
    });
}

#[test]
fn traversal_limits_accept_exact_and_stop_at_plus_one() {
    futures::executor::block_on(async {
        let one_child = Enumerator::default().with("/source/", vec![Entry::file("one")]);
        let exact_visited = execute_recursive_mutation(
            request(DavMutationOperation::Delete),
            &one_child,
            &Port::default(),
            &DavNeverCancelled,
            limits(2, 2, 1, 1, 2),
        )
        .await;
        assert!(exact_visited.is_complete_success());

        let visited_plus_one = execute_recursive_mutation(
            request(DavMutationOperation::Delete),
            &one_child,
            &Port::default(),
            &DavNeverCancelled,
            limits(1, 2, 1, 1, 2),
        )
        .await;
        assert_eq!(
            visited_plus_one.stop,
            Some(DavMutationStop::InsufficientStorage)
        );

        let two_children =
            Enumerator::default().with("/source/", vec![Entry::file("one"), Entry::file("two")]);
        let queue_plus_one = execute_recursive_mutation(
            request(DavMutationOperation::Delete),
            &two_children,
            &Port::default(),
            &DavNeverCancelled,
            limits(3, 2, 1, 1, 2),
        )
        .await;
        assert_eq!(
            queue_plus_one.stop,
            Some(DavMutationStop::InsufficientStorage)
        );

        let nested = Enumerator::default()
            .with("/source/", vec![Entry::collection("nested")])
            .with("/source/nested/", vec![Entry::file("leaf")]);
        let depth_plus_one = execute_recursive_mutation(
            request(DavMutationOperation::Delete),
            &nested,
            &Port::default(),
            &DavNeverCancelled,
            limits(3, 3, 1, 1, 2),
        )
        .await;
        assert_eq!(
            depth_plus_one.stop,
            Some(DavMutationStop::InsufficientStorage)
        );
    });
}

#[test]
fn directory_page_limit_accepts_exact_and_stops_at_plus_one() {
    futures::executor::block_on(async {
        let enumerator = Enumerator::default().with(
            "/source/",
            vec![Entry::file("a"), Entry::file("b"), Entry::file("c")],
        );
        let exact = execute_recursive_mutation(
            request(DavMutationOperation::Delete),
            &enumerator,
            &Port::default(),
            &DavNeverCancelled,
            limits_with_pages(4, 4, 1, 1, 2, 2, 3),
        )
        .await;
        assert!(exact.is_complete_success());

        let plus_one = execute_recursive_mutation(
            request(DavMutationOperation::Delete),
            &enumerator,
            &Port::default(),
            &DavNeverCancelled,
            limits_with_pages(4, 4, 1, 1, 1, 2, 3),
        )
        .await;
        assert_eq!(plus_one.stop, Some(DavMutationStop::InsufficientStorage));
        assert_eq!(plus_one.progress.completed_mutations, 0);
    });
}
