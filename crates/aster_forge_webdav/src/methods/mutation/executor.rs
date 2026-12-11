//! The bounded, non-recursive work-stack executor for recursive mutations.

use http::StatusCode;

use crate::methods::resource::is_inside;
use crate::{
    methods::resource::DavMutationFailure,
    methods::traversal::{DavCancellation, DavTraversalBudget, DavTraversalError},
    ports::backend::{DavDirectoryEnumerator, DavResourceKind},
    wire::headers::{DavOverwrite, DavTreeDepth},
};

use super::children::{
    merge_transfer_children_or_stop, read_children, record_directory_read_failure,
    stop_from_traversal,
};
use super::tree::tree_transfer;
use super::{
    DavMutationCommand, DavMutationExecutorLimits, DavMutationOperation, DavMutationOutcome,
    DavMutationPort, DavMutationRequest, DavMutationStepKind, DavMutationStop,
    DavMutationTargetRole, DavTreeTransferOutcome, Frame, Work,
};

/// Executes a bounded recursive COPY, MOVE, or DELETE.
///
/// A COPY or MOVE that involves a collection is first offered to
/// [`DavMutationPort::transfer_tree`], which commits it as a whole without using the traversal
/// limits. Node-by-node execution starts only if the port declines.
///
/// A collection failure prunes that subtree. Failures in one child are recorded while eligible
/// siblings continue. Collection removal is post-order and is skipped after any descendant
/// failure, preserving namespace consistency.
///
/// # Errors
///
/// Invalid request shapes return a typed backend-style stop outcome rather than invoking the port.
///
/// The walk knows only the paths of the collections it lists. It names each one through
/// [`DavResolve::resolve`](crate::ports::backend::DavResolve::resolve) once, then reads its pages.
#[expect(
    clippy::too_many_lines,
    reason = "the iterative state machine keeps queue accounting, frame propagation, and cancellation order visible in one loop"
)]
pub async fn execute_recursive_mutation<E, P, C>(
    request: DavMutationRequest,
    enumerator: &E,
    port: &P,
    cancellation: &C,
    limits: DavMutationExecutorLimits,
) -> DavMutationOutcome
where
    E: DavDirectoryEnumerator,
    P: DavMutationPort,
    C: DavCancellation,
{
    let operation = request.operation;
    let destination_existed = request.destination_existed;
    let members = request.depth;
    let overwrite = request.overwrite;
    let request_target = request
        .destination
        .as_ref()
        .unwrap_or(&request.source)
        .clone();
    let request_source = request.source.clone();
    let mut failures = Vec::new();
    let mut stop = None;
    let mut budget = match DavTraversalBudget::new(limits.traversal) {
        Ok(budget)
            if limits.directory_page_entries != 0 && limits.maximum_directory_entries != 0 =>
        {
            budget
        }
        Ok(budget) => {
            return DavMutationOutcome {
                operation,
                request_target,
                source: request_source,
                destination_existed,
                failures,
                stop: Some(DavMutationStop::InsufficientStorage),
                progress: budget.progress(),
            };
        }
        Err(error) => {
            return DavMutationOutcome {
                operation,
                request_target,
                source: request_source,
                destination_existed,
                failures,
                stop: Some(stop_from_traversal(error)),
                progress: error.progress,
            };
        }
    };

    if let Some(status) = refused_transfer(&request) {
        failures.push(DavMutationFailure::status(
            request_target.clone(),
            status.as_u16(),
        ));
        return DavMutationOutcome {
            operation,
            request_target,
            source: request_source,
            destination_existed,
            failures,
            stop: None,
            progress: budget.progress(),
        };
    }

    let root = match (
        operation,
        request.source_kind,
        request.destination,
        request.destination_kind,
    ) {
        (DavMutationOperation::Move, DavResourceKind::Collection, Some(_), _)
            if members == DavTreeDepth::Zero =>
        {
            return DavMutationOutcome {
                operation,
                request_target,
                source: request_source,
                destination_existed,
                failures,
                stop: Some(DavMutationStop::Backend),
                progress: budget.progress(),
            };
        }
        (DavMutationOperation::Delete, kind, _, _) => Work::DeleteNode {
            path: request.source,
            is_collection: kind == DavResourceKind::Collection,
            role: DavMutationTargetRole::Source,
            depth: 0,
            parent: None,
        },
        (
            DavMutationOperation::Copy | DavMutationOperation::Move,
            DavResourceKind::File,
            Some(collection),
            Some(DavResourceKind::Collection),
        ) => {
            // The mount root has no non-collection path, so a file cannot replace it.
            let Some(file) = collection.member_path() else {
                return DavMutationOutcome {
                    operation,
                    request_target,
                    source: request_source,
                    destination_existed,
                    failures,
                    stop: Some(DavMutationStop::Backend),
                    progress: budget.progress(),
                };
            };
            Work::ReplaceWithFile {
                source: request.source,
                collection,
                file,
                depth: 0,
                parent: None,
            }
        }
        (
            DavMutationOperation::Copy | DavMutationOperation::Move,
            DavResourceKind::File,
            Some(destination),
            _,
        ) => Work::TransferFile {
            source: request.source,
            destination,
            depth: 0,
            parent: None,
        },
        (
            DavMutationOperation::Copy | DavMutationOperation::Move,
            DavResourceKind::Collection,
            Some(destination),
            _,
        ) => Work::TransferDirectory {
            source: request.source,
            destination,
            depth: 0,
            parent: None,
        },
        _ => {
            return DavMutationOutcome {
                operation,
                request_target,
                source: request_source,
                destination_existed,
                failures,
                stop: Some(DavMutationStop::Backend),
                progress: budget.progress(),
            };
        }
    };

    if let Some(transfer) = tree_transfer(operation, &root, members, overwrite) {
        let mut outcome = DavMutationOutcome {
            operation,
            request_target: request_target.clone(),
            source: request_source.clone(),
            destination_existed,
            failures: Vec::new(),
            stop: None,
            progress: budget.progress(),
        };
        if let Err(error) = budget.checkpoint(cancellation) {
            outcome.stop = Some(stop_from_traversal(error));
            return outcome;
        }
        // Every result but `Declined` returns here, so no step can follow a transfer that
        // committed, failed, or may have committed.
        match port.transfer_tree(transfer).await {
            Ok(DavTreeTransferOutcome::Declined) => {}
            Ok(DavTreeTransferOutcome::Committed { replaced }) => {
                budget.record_completed_mutation();
                outcome.destination_existed = replaced;
                outcome.progress = budget.progress();
                return outcome;
            }
            Err(error) => {
                outcome.stop = budget.record_failure().err().map(stop_from_traversal);
                outcome.failures.push(error.into_failure(
                    operation,
                    transfer.source,
                    Some(transfer.destination),
                ));
                outcome.progress = budget.progress();
                return outcome;
            }
        }
    }

    let mut work = vec![root];
    if let Err(error) = budget.reserve_work(1) {
        stop = Some(stop_from_traversal(error));
    }
    let mut frames = Vec::new();

    while stop.is_none() {
        let item = match next_work(&mut work, &mut budget, cancellation) {
            NextWork::Run(item) => item,
            NextWork::Drained => break,
            NextWork::Stopped(reason) => {
                stop = Some(reason);
                break;
            }
        };

        match item {
            Work::TransferFile {
                source,
                destination,
                depth,
                parent,
            } => {
                if let Err(error) = budget.visit(depth) {
                    stop = Some(stop_from_traversal(error));
                    continue;
                }
                let frame = parent.unwrap_or_else(|| {
                    let frame = frames.len();
                    frames.push(Frame {
                        parent: None,
                        failed: false,
                    });
                    frame
                });
                let step_kind = if operation == DavMutationOperation::Move {
                    DavMutationStepKind::MoveFile
                } else {
                    DavMutationStepKind::CopyFile
                };
                let command = DavMutationCommand {
                    operation,
                    step: step_kind,
                    role: DavMutationTargetRole::Destination,
                    source,
                    destination: Some(destination),
                    overwrite,
                };
                if let Err(error) = apply_step(
                    port,
                    command,
                    frame,
                    &mut frames,
                    &mut failures,
                    &mut budget,
                )
                .await
                {
                    stop = Some(stop_from_traversal(error));
                }
            }
            Work::ReplaceWithFile {
                source,
                collection,
                file,
                depth,
                parent,
            } => {
                let frame = frames.len();
                frames.push(Frame {
                    parent,
                    failed: false,
                });
                let next = [
                    Work::DeleteNode {
                        path: collection,
                        is_collection: true,
                        role: DavMutationTargetRole::Destination,
                        depth,
                        parent: Some(frame),
                    },
                    Work::FinalizeFileReplacement {
                        source,
                        file,
                        depth,
                        frame,
                    },
                ];
                if let Err(error) = budget.reserve_work(next.len()) {
                    stop = Some(stop_from_traversal(error));
                    continue;
                }
                work.extend(next.into_iter().rev());
            }
            Work::TransferDirectory {
                source,
                destination,
                depth,
                parent,
            } => {
                if let Err(error) = budget.visit(depth) {
                    stop = Some(stop_from_traversal(error));
                    continue;
                }
                let frame = frames.len();
                frames.push(Frame {
                    parent,
                    failed: false,
                });
                let command = DavMutationCommand {
                    operation,
                    step: DavMutationStepKind::PrepareCollection,
                    role: DavMutationTargetRole::Destination,
                    source: source.clone(),
                    destination: Some(destination.clone()),
                    overwrite,
                };
                let applied = match apply_step(
                    port,
                    command,
                    frame,
                    &mut frames,
                    &mut failures,
                    &mut budget,
                )
                .await
                {
                    Ok(applied) => applied,
                    Err(error) => {
                        stop = Some(stop_from_traversal(error));
                        false
                    }
                };
                if !applied {
                    propagate_frame_failure(frame, &mut frames);
                    continue;
                }
                if members == DavTreeDepth::Zero {
                    propagate_frame_failure(frame, &mut frames);
                    continue;
                }

                let source_children =
                    match read_children(enumerator, &source, cancellation, limits).await {
                        Ok(children) => children,
                        Err(error) => {
                            record_directory_read_failure(
                                error,
                                source,
                                frame,
                                &mut frames,
                                &mut failures,
                                &mut budget,
                                &mut stop,
                            );
                            propagate_frame_failure(frame, &mut frames);
                            continue;
                        }
                    };
                // With `Overwrite: F` this transfer created the destination, so whatever else is
                // in it now belongs to another request. It is neither read nor deleted.
                let destination_children = if overwrite == DavOverwrite::Allowed {
                    match read_children(enumerator, &destination, cancellation, limits).await {
                        Ok(children) => children,
                        Err(error) => {
                            record_directory_read_failure(
                                error,
                                destination,
                                frame,
                                &mut frames,
                                &mut failures,
                                &mut budget,
                                &mut stop,
                            );
                            propagate_frame_failure(frame, &mut frames);
                            continue;
                        }
                    }
                } else {
                    Vec::new()
                };
                let Some(child_depth) = depth.checked_add(1) else {
                    stop = Some(DavMutationStop::InsufficientStorage);
                    continue;
                };
                let Some(mut next) = merge_transfer_children_or_stop(
                    &destination,
                    &source_children,
                    &destination_children,
                    child_depth,
                    frame,
                    &mut frames,
                    &mut stop,
                ) else {
                    continue;
                };
                next.push(Work::FinalizeTransfer { source, frame });
                if let Err(error) = budget.reserve_work(next.len()) {
                    stop = Some(stop_from_traversal(error));
                    continue;
                }
                work.extend(next.into_iter().rev());
            }
            Work::DeleteNode {
                path,
                is_collection: false,
                role,
                depth,
                parent,
            } => {
                if let Err(error) = budget.visit(depth) {
                    stop = Some(stop_from_traversal(error));
                    continue;
                }
                let frame = parent.unwrap_or_else(|| {
                    let frame = frames.len();
                    frames.push(Frame {
                        parent: None,
                        failed: false,
                    });
                    frame
                });
                let command = DavMutationCommand {
                    operation,
                    step: DavMutationStepKind::DeleteFile,
                    role,
                    source: path,
                    destination: None,
                    overwrite,
                };
                if let Err(error) = apply_step(
                    port,
                    command,
                    frame,
                    &mut frames,
                    &mut failures,
                    &mut budget,
                )
                .await
                {
                    stop = Some(stop_from_traversal(error));
                }
            }
            Work::DeleteNode {
                path,
                is_collection: true,
                role,
                depth,
                parent,
            } => {
                if let Err(error) = budget.visit(depth) {
                    stop = Some(stop_from_traversal(error));
                    continue;
                }
                let frame = frames.len();
                frames.push(Frame {
                    parent,
                    failed: false,
                });
                let children = match read_children(enumerator, &path, cancellation, limits).await {
                    Ok(children) => children,
                    Err(error) => {
                        record_directory_read_failure(
                            error,
                            path.clone(),
                            frame,
                            &mut frames,
                            &mut failures,
                            &mut budget,
                            &mut stop,
                        );
                        propagate_frame_failure(frame, &mut frames);
                        continue;
                    }
                };
                let Some(child_depth) = depth.checked_add(1) else {
                    stop = Some(DavMutationStop::InsufficientStorage);
                    continue;
                };
                let mut next = Vec::with_capacity(children.len().saturating_add(1));
                for child in children {
                    next.push(Work::DeleteNode {
                        path: child.path,
                        is_collection: child.is_collection,
                        role,
                        depth: child_depth,
                        parent: Some(frame),
                    });
                }
                next.push(Work::FinalizeDelete { path, role, frame });
                if let Err(error) = budget.reserve_work(next.len()) {
                    stop = Some(stop_from_traversal(error));
                    continue;
                }
                work.extend(next.into_iter().rev());
            }
            Work::FinalizeTransfer { source, frame } => {
                if operation != DavMutationOperation::Move || Frame::failed(&frames, frame) {
                    propagate_frame_failure(frame, &mut frames);
                    continue;
                }
                let command = DavMutationCommand {
                    operation,
                    step: DavMutationStepKind::DeleteCollection,
                    role: DavMutationTargetRole::Source,
                    source,
                    destination: None,
                    overwrite,
                };
                if let Err(error) = apply_step(
                    port,
                    command,
                    frame,
                    &mut frames,
                    &mut failures,
                    &mut budget,
                )
                .await
                {
                    stop = Some(stop_from_traversal(error));
                }
                propagate_frame_failure(frame, &mut frames);
            }
            Work::FinalizeFileReplacement {
                source,
                file,
                depth,
                frame,
            } => {
                if Frame::failed(&frames, frame) {
                    propagate_frame_failure(frame, &mut frames);
                    continue;
                }
                if let Err(error) = budget.visit(depth) {
                    stop = Some(stop_from_traversal(error));
                    continue;
                }
                let step_kind = if operation == DavMutationOperation::Move {
                    DavMutationStepKind::MoveFile
                } else {
                    DavMutationStepKind::CopyFile
                };
                let command = DavMutationCommand {
                    operation,
                    step: step_kind,
                    role: DavMutationTargetRole::Destination,
                    source,
                    destination: Some(file),
                    overwrite,
                };
                if let Err(error) = apply_step(
                    port,
                    command,
                    frame,
                    &mut frames,
                    &mut failures,
                    &mut budget,
                )
                .await
                {
                    stop = Some(stop_from_traversal(error));
                }
                propagate_frame_failure(frame, &mut frames);
            }
            Work::FinalizeDelete { path, role, frame } => {
                if Frame::failed(&frames, frame) {
                    propagate_frame_failure(frame, &mut frames);
                    continue;
                }
                let command = DavMutationCommand {
                    operation,
                    step: DavMutationStepKind::DeleteCollection,
                    role,
                    source: path,
                    destination: None,
                    overwrite,
                };
                if let Err(error) = apply_step(
                    port,
                    command,
                    frame,
                    &mut frames,
                    &mut failures,
                    &mut budget,
                )
                .await
                {
                    stop = Some(stop_from_traversal(error));
                }
                propagate_frame_failure(frame, &mut frames);
            }
        }
    }

    DavMutationOutcome {
        operation,
        request_target,
        source: request_source,
        destination_existed,
        failures,
        stop,
        progress: budget.progress(),
    }
}

/// Returns the status of a COPY or MOVE that must not start.
///
/// The planner refuses the same requests. They are checked again here because executing them
/// deletes data.
fn refused_transfer(request: &DavMutationRequest) -> Option<StatusCode> {
    let destination = request.destination.as_ref()?;
    if request.operation == DavMutationOperation::Delete {
        return None;
    }
    // RFC 4918 §9.8.4 and §9.9.3: replacing the destination would delete the source inside it.
    if is_inside(destination.as_str(), request.source.as_str()) {
        return Some(StatusCode::FORBIDDEN);
    }
    // RFC 4918 §9.8.4: `Overwrite: F` protects an existing destination.
    let destination_exists = request.destination_existed || request.destination_kind.is_some();
    (request.overwrite == DavOverwrite::Forbidden && destination_exists)
        .then_some(StatusCode::PRECONDITION_FAILED)
}

/// What the executor does next.
enum NextWork {
    /// Run this step; nothing has committed it yet.
    Run(Work),
    /// Every queued step has run: the outcome is final, whatever cancellation says now.
    Drained,
    /// Stop before running a pending step.
    Stopped(DavMutationStop),
}

/// Takes the next step, observing cancellation only while a step is still pending.
///
/// RFC 4918 §9.6 and §13: a step that committed is reported with its real status. Taking the
/// step before the checkpoint means cancellation can only stop work that has not run; it can
/// never relabel the last committed step of a drained queue as cancelled.
fn next_work<C: DavCancellation>(
    work: &mut Vec<Work>,
    budget: &mut DavTraversalBudget,
    cancellation: &C,
) -> NextWork {
    let Some(item) = work.pop() else {
        return NextWork::Drained;
    };
    if let Err(error) = budget.checkpoint(cancellation) {
        return NextWork::Stopped(stop_from_traversal(error));
    }
    budget.complete_work();
    NextWork::Run(item)
}

async fn apply_step<P: DavMutationPort>(
    port: &P,
    command: DavMutationCommand,
    frame: usize,
    frames: &mut [Frame],
    failures: &mut Vec<DavMutationFailure>,
    budget: &mut DavTraversalBudget,
) -> Result<bool, DavTraversalError> {
    let (operation, source, destination) = (
        command.operation,
        command.source.clone(),
        command.destination.clone(),
    );
    match port.execute(command).await {
        Ok(()) => {
            budget.record_completed_mutation();
            Ok(true)
        }
        Err(error) => {
            Frame::mark_failed(frames, frame);
            budget.record_failure()?;
            failures.push(error.into_failure(operation, &source, destination.as_ref()));
            Ok(false)
        }
    }
}

pub(super) fn propagate_frame_failure(frame: usize, frames: &mut [Frame]) {
    if !Frame::failed(frames, frame) {
        return;
    }
    if let Some(parent) = frames.get(frame).and_then(|frame| frame.parent) {
        Frame::mark_failed(frames, parent);
    }
}
