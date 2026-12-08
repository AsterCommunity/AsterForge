//! RFC 4918 §9.8.4 and §9.9.3: with `Overwrite: T` a file replacing a collection first deletes
//! the collection, then creates the file at the destination. The file's path is the destination
//! member's non-collection path, never the collection alias that was just deleted.

use super::*;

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
                destination_existed: true,
                overwrite: DavOverwrite::Allowed,
                depth: DavMutationDepth::Infinity,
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
        assert_eq!(transfer.affected_path().as_str(), "/to");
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
            destination_existed: true,
            overwrite: DavOverwrite::Allowed,
            depth: DavMutationDepth::Infinity,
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
