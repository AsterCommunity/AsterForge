//! RFC 4918 §9.6 and §13: a committed step is reported with its real status, and cancellation
//! only stops steps that have not committed. Each test pauses the port after its commit, cancels
//! during that pause, and then lets the port return.

#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use aster_forge_utils::http_validators::Existence;
use futures::channel::oneshot;

use super::*;

/// A port that commits every command and pauses after committing the `pause_at`-th one (1-based)
/// until the test resumes it.
struct PausingPort {
    pause_at: usize,
    commands: Mutex<Vec<DavMutationCommand>>,
    committed: Mutex<Option<oneshot::Sender<()>>>,
    resume: Mutex<Option<oneshot::Receiver<()>>>,
}

impl PausingPort {
    fn new(pause_at: usize) -> (Self, oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (committed_sender, committed) = oneshot::channel();
        let (resume, resume_receiver) = oneshot::channel();
        let port = Self {
            pause_at,
            commands: Mutex::new(Vec::new()),
            committed: Mutex::new(Some(committed_sender)),
            resume: Mutex::new(Some(resume_receiver)),
        };
        (port, committed, resume)
    }

    fn commands(&self) -> Vec<DavMutationCommand> {
        self.commands.lock().unwrap().clone()
    }
}

impl DavMutationPort for PausingPort {
    fn transfer_tree(
        &self,
        _transfer: DavTreeTransfer<'_>,
    ) -> impl Future<Output = Result<DavTreeTransferOutcome, DavMutationStepError>> {
        std::future::ready(Ok(DavTreeTransferOutcome::Declined))
    }

    fn execute(
        &self,
        command: DavMutationCommand,
    ) -> impl Future<Output = Result<(), DavMutationStepError>> + Send {
        let mut commands = self.commands.lock().unwrap();
        commands.push(command);
        let pause = commands.len() == self.pause_at;
        drop(commands);
        let (committed, resume) = if pause {
            (
                self.committed.lock().unwrap().take(),
                self.resume.lock().unwrap().take(),
            )
        } else {
            (None, None)
        };
        async move {
            if let Some(committed) = committed {
                committed.send(()).unwrap();
            }
            if let Some(resume) = resume {
                resume.await.unwrap();
            }
            Ok(())
        }
    }
}

/// Runs `request` with the port paused after its `pause_at`-th commit; the cancellation arrives
/// during that pause.
fn run_cancelled_after_commit(
    request: DavMutationRequest,
    enumerator: &Enumerator,
    pause_at: usize,
) -> (
    aster_forge_webdav::methods::mutation::DavMutationOutcome,
    Vec<DavMutationCommand>,
) {
    let (port, committed, resume) = PausingPort::new(pause_at);
    let cancellation = DavCancellationToken::new();
    let execution = execute_recursive_mutation(
        request,
        enumerator,
        &port,
        &cancellation,
        limits(16, 16, 4, 4, 8),
    );
    let controller = async {
        committed.await.unwrap();
        cancellation.cancel();
        resume.send(()).unwrap();
    };
    let (outcome, ()) = futures::executor::block_on(futures::future::join(execution, controller));
    let commands = port.commands();
    (outcome, commands)
}

fn status(outcome: &aster_forge_webdav::methods::mutation::DavMutationOutcome) -> StatusCode {
    mutation_outcome_response("/webdav", outcome, DavMultiStatusLimits::default())
        .unwrap()
        .status
}

/// RFC 4918 §9.6: a DELETE whose only step committed succeeded, so it is a 204, not a 207 that
/// reports the deleted resource as 503.
#[test]
fn rfc4918_9_6_committed_last_delete_is_reported_as_deleted() {
    let request = DavMutationRequest {
        operation: DavMutationOperation::Delete,
        source: DavPath::new("/file.txt").unwrap(),
        source_kind: DavResourceKind::File,
        destination: None,
        destination_kind: None,
        destination_before: Existence::Missing,
        overwrite: DavOverwrite::Allowed,
        depth: DavTreeDepth::Infinity,
    };
    let (outcome, commands) = run_cancelled_after_commit(request, &Enumerator::default(), 1);

    assert_eq!(commands.len(), 1);
    assert_eq!(outcome.stop, None);
    assert!(outcome.is_complete_success(), "{outcome:?}");
    assert_eq!(status(&outcome), StatusCode::NO_CONTENT);
}

/// The collection's own removal is the last step: once it committed, the whole DELETE did.
#[test]
fn rfc4918_9_6_committed_collection_removal_is_reported_as_deleted() {
    let enumerator = Enumerator::default().with("/source/", vec![Entry::file("a")]);
    let (outcome, commands) =
        run_cancelled_after_commit(request(DavMutationOperation::Delete), &enumerator, 2);

    assert_eq!(commands.len(), 2);
    assert_eq!(commands[1].step, DavMutationStepKind::DeleteCollection);
    assert!(outcome.is_complete_success(), "{outcome:?}");
    assert_eq!(status(&outcome), StatusCode::NO_CONTENT);
}

/// A COPY whose last step committed created the destination: 201, not 207.
#[test]
fn rfc4918_9_8_committed_last_copy_is_reported_as_created() {
    let request = DavMutationRequest {
        operation: DavMutationOperation::Copy,
        source: DavPath::new("/from.txt").unwrap(),
        source_kind: DavResourceKind::File,
        destination: Some(DavPath::new("/to.txt").unwrap()),
        destination_kind: None,
        destination_before: Existence::Missing,
        overwrite: DavOverwrite::Allowed,
        depth: DavTreeDepth::Infinity,
    };
    let (outcome, _) = run_cancelled_after_commit(request, &Enumerator::default(), 1);

    assert!(outcome.is_complete_success(), "{outcome:?}");
    assert_eq!(status(&outcome), StatusCode::CREATED);
}

/// RFC 4918 §9.6.1 and §13: cancellation still stops the steps that have not committed, and the
/// response reports the request target, which was not removed, with 503.
#[test]
fn rfc4918_13_cancellation_stops_only_uncommitted_steps() {
    let enumerator =
        Enumerator::default().with("/source/", vec![Entry::file("a"), Entry::file("b")]);
    let (outcome, commands) =
        run_cancelled_after_commit(request(DavMutationOperation::Delete), &enumerator, 1);

    assert_eq!(commands.len(), 1);
    assert_eq!(commands[0].source.as_str(), "/source/a");
    assert_eq!(outcome.stop, Some(DavMutationStop::Cancelled));
    assert_eq!(outcome.progress.completed_mutations, 1);
    let response =
        mutation_outcome_response("/webdav", &outcome, DavMultiStatusLimits::default()).unwrap();
    assert_eq!(response.status, StatusCode::MULTI_STATUS);
    let DavResponseBody::Bytes(body) = response.body else {
        panic!("a Multi-Status body");
    };
    let body = String::from_utf8(body.to_vec()).unwrap();
    assert!(body.contains("/webdav/source/"), "{body}");
    assert!(body.contains("503"), "{body}");
}
