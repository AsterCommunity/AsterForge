//! RFC 4918 §9.8.4 and §9.9.3: with `Overwrite: T` a file replacing a collection first deletes
//! the collection, then creates the file at the destination. The file's path is the destination
//! member's non-collection path, never the collection alias that was just deleted.

use super::*;
use aster_forge_utils::http_validators::Existence;

fn transfer(commands: &[DavMutationCommand]) -> &DavMutationCommand {
    commands
        .iter()
        .find(|command| {
            matches!(
                command.step,
                DavMutationStepKind::CopyFile | DavMutationStepKind::MoveFile
            )
        })
        .expect("the file transfer step")
}

#[test]
fn rfc4918_9_8_4_file_replacing_the_request_collection_targets_the_file_path() {
    let enumerator = Enumerator::default().with("/to/", vec![Entry::file("old.txt")]);
    for operation in [DavMutationOperation::Copy, DavMutationOperation::Move] {
        let port = Port::default();
        let outcome = futures::executor::block_on(execute_recursive_mutation(
            DavMutationRequest {
                operation,
                source: DavPath::new("/from.txt").unwrap(),
                source_kind: DavResourceKind::File,
                destination: Some(DavPath::new("/to/").unwrap()),
                destination_kind: Some(DavResourceKind::Collection),
                destination_before: Existence::Exists,
                overwrite: DavOverwrite::Allowed,
                depth: DavTreeDepth::Infinity,
            },
            &enumerator,
            &port,
            &DavNeverCancelled,
            limits(8, 8, 2, 3, 8),
        ));

        assert!(outcome.is_complete_success(), "{outcome:?}");
        let commands = port.commands();
        assert!(commands.iter().any(|command| {
            command.step == DavMutationStepKind::DeleteCollection
                && command.source.as_str() == "/to/"
        }));
        let transfer = transfer(&commands);
        assert_eq!(transfer.source.as_str(), "/from.txt");
        assert_eq!(transfer.destination.as_ref().unwrap().as_str(), "/to");
    }
}

#[test]
fn rfc4918_9_8_4_file_replacing_a_member_collection_targets_the_member_file_path() {
    let enumerator = Enumerator::default()
        .with("/source/", vec![Entry::file("same")])
        .with("/destination/", vec![Entry::collection("same")])
        .with("/destination/same/", vec![Entry::file("old.txt")]);
    let port = Port::default();
    let outcome = futures::executor::block_on(execute_recursive_mutation(
        request(DavMutationOperation::Copy),
        &enumerator,
        &port,
        &DavNeverCancelled,
        limits(16, 16, 4, 4, 8),
    ));

    assert!(outcome.is_complete_success(), "{outcome:?}");
    let commands = port.commands();
    let transfer = transfer(&commands);
    assert_eq!(transfer.source.as_str(), "/source/same");
    assert_eq!(
        transfer.destination.as_ref().unwrap().as_str(),
        "/destination/same"
    );
}

/// The mount root contains every source and can't become a file: 403 before any step runs.
#[test]
fn file_cannot_replace_the_mount_root() {
    let port = Port::default();
    let outcome = futures::executor::block_on(execute_recursive_mutation(
        DavMutationRequest {
            operation: DavMutationOperation::Copy,
            source: DavPath::new("/from.txt").unwrap(),
            source_kind: DavResourceKind::File,
            destination: Some(DavPath::root()),
            destination_kind: Some(DavResourceKind::Collection),
            destination_before: Existence::Exists,
            overwrite: DavOverwrite::Allowed,
            depth: DavTreeDepth::Infinity,
        },
        &Enumerator::default(),
        &port,
        &DavNeverCancelled,
        limits(8, 8, 2, 3, 8),
    ));

    let response =
        mutation_outcome_response("/webdav", &outcome, DavMultiStatusLimits::default()).unwrap();
    assert_eq!(response.status, StatusCode::FORBIDDEN);
    assert_eq!(port.commands(), Vec::<DavMutationCommand>::new());
}

#[test]
fn file_replacement_deletes_destination_collection_postorder_before_transfer() {
    futures::executor::block_on(async {
        let enumerator = Enumerator::default()
            .with("/to/", vec![Entry::collection("nested")])
            .with("/to/nested/", vec![Entry::file("old.txt")]);
        let port = Port::default();
        let outcome = execute_recursive_mutation(
            DavMutationRequest {
                operation: DavMutationOperation::Copy,
                source: DavPath::new("/from.txt").unwrap(),
                source_kind: DavResourceKind::File,
                destination: Some(DavPath::new("/to/").unwrap()),
                destination_kind: Some(DavResourceKind::Collection),
                destination_before: Existence::Exists,
                overwrite: DavOverwrite::Allowed,
                depth: DavTreeDepth::Zero,
            },
            &enumerator,
            &port,
            &DavNeverCancelled,
            limits(8, 8, 2, 3, 8),
        )
        .await;

        assert!(outcome.is_complete_success());
        let commands = port.commands();
        let leaf = commands
            .iter()
            .position(|command| command.source.as_str() == "/to/nested/old.txt")
            .unwrap();
        let nested = commands
            .iter()
            .position(|command| command.source.as_str() == "/to/nested/")
            .unwrap();
        let root = commands
            .iter()
            .position(|command| command.source.as_str() == "/to/")
            .unwrap();
        let transfer = commands
            .iter()
            .position(|command| command.step == DavMutationStepKind::CopyFile)
            .unwrap();
        assert!(leaf < nested && nested < root && root < transfer);
    });
}

#[test]
fn failed_collection_replacement_does_not_transfer_file() {
    futures::executor::block_on(async {
        let enumerator = Enumerator::default().with("/to/", vec![Entry::file("locked.txt")]);
        let locked_path = "/to/locked.txt";
        let locked = DavPath::new(locked_path).unwrap();
        let port = Port::default().failing(
            locked_path,
            DavMutationStepError::Locked(DavLockRefusal::TokenNotSubmitted {
                checked: Some(locked.clone()),
                lock_root: locked,
            }),
        );
        let outcome = execute_recursive_mutation(
            DavMutationRequest {
                operation: DavMutationOperation::Move,
                source: DavPath::new("/from.txt").unwrap(),
                source_kind: DavResourceKind::File,
                destination: Some(DavPath::new("/to/").unwrap()),
                destination_kind: Some(DavResourceKind::Collection),
                destination_before: Existence::Exists,
                overwrite: DavOverwrite::Allowed,
                depth: DavTreeDepth::Zero,
            },
            &enumerator,
            &port,
            &DavNeverCancelled,
            limits(8, 8, 2, 2, 8),
        )
        .await;

        assert_eq!(outcome.failures.len(), 1);
        assert!(
            port.commands()
                .iter()
                .all(|command| command.step != DavMutationStepKind::MoveFile)
        );
        assert_eq!(
            mutation_outcome_response("/webdav", &outcome, DavMultiStatusLimits::default())
                .unwrap()
                .status,
            StatusCode::MULTI_STATUS
        );
    });
}

#[test]
fn matching_file_replaces_destination_collection_and_siblings_continue() {
    futures::executor::block_on(async {
        let enumerator = Enumerator::default()
            .with(
                "/source/",
                vec![Entry::file("same"), Entry::file("sibling.txt")],
            )
            .with("/destination/", vec![Entry::collection("same")])
            .with("/destination/same/", vec![Entry::file("old.txt")]);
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
        let collection_delete = commands
            .iter()
            .position(|command| {
                command.step == DavMutationStepKind::DeleteCollection
                    && command.source.as_str() == "/destination/same/"
            })
            .unwrap();
        let matching_transfer = commands
            .iter()
            .position(|command| {
                command.step == DavMutationStepKind::CopyFile
                    && command.source.as_str() == "/source/same"
            })
            .unwrap();
        assert!(collection_delete < matching_transfer);
        assert!(commands.iter().any(|command| {
            command.step == DavMutationStepKind::CopyFile
                && command.source.as_str() == "/source/sibling.txt"
        }));
    });
}
