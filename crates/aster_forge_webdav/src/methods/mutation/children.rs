//! Directory reads and child scheduling for the recursive mutation executor.

use crate::{
    methods::resource::DavMutationFailure,
    methods::traversal::{
        DavCancellation, DavDirectoryPageState, DavDirectoryReadError, DavTraversalBudget,
        DavTraversalError, DavTraversalErrorKind, read_next_directory_page,
    },
    path::{DavPath, DavPathError},
    ports::backend::{
        DavBackendError, DavBackendErrorKind, DavDirectoryEntry, DavDirectoryEnumerator,
        DavMetaData,
    },
};

use super::executor::propagate_frame_failure;
use super::{
    Child, DavMutationExecutorLimits, DavMutationStop, DavMutationTargetRole, Frame, Work,
    backend_failure,
};

pub(super) async fn read_children<E: DavDirectoryEnumerator, C: DavCancellation>(
    enumerator: &E,
    path: &DavPath,
    cancellation: &C,
    limits: DavMutationExecutorLimits,
) -> Result<Vec<Child>, DavDirectoryReadError> {
    if cancellation.is_cancelled() {
        return Err(DavDirectoryReadError::Cancelled);
    }
    // The walk knows only the paths below the request's resource: each collection it lists is
    // resolved once, through the one resolution port, never once per page.
    let collection = enumerator
        .resolve(path)
        .await
        .map_err(DavBackendError::from)?;
    let mut state = DavDirectoryPageState::new();
    let mut children = Vec::new();
    while let Some(page) = read_next_directory_page(
        enumerator,
        &collection,
        &mut state,
        limits.directory_page_entries,
        limits.directory_pages,
        cancellation,
    )
    .await?
    {
        if children
            .len()
            .checked_add(page.entries.len())
            .is_none_or(|count| count > limits.maximum_directory_entries)
        {
            // More members than the walk may hold: a traversal bound, which stops the walk as
            // a page limit does.
            return Err(DavDirectoryReadError::PageLimitExceeded);
        }
        for entry in page.entries {
            let is_collection = entry.metadata().is_dir();
            let name = bytes::Bytes::copy_from_slice(entry.name());
            #[expect(
                clippy::map_err_ignore,
                reason = "`DavBackendError` holds a kind only: a listed child name that no \
                          `DavPath` accepts is the backend's internal failure"
            )]
            let child_path = path.join_child(&name, is_collection).map_err(|_| {
                DavDirectoryReadError::Backend(crate::ports::backend::DavBackendError::new(
                    DavBackendErrorKind::Internal,
                ))
            })?;
            children.push(Child {
                name,
                key: bytes::Bytes::copy_from_slice(entry.stable_key()),
                path: child_path,
                is_collection,
            });
        }
    }
    Ok(children)
}

fn merge_transfer_children(
    destination_root: &DavPath,
    source: &[Child],
    destination: &[Child],
    depth: usize,
    frame: usize,
) -> Result<Vec<Work>, DavPathError> {
    let mut work = Vec::with_capacity(source.len().saturating_add(destination.len()));
    let order = |left: &&Child, right: &&Child| {
        left.namespace_name()
            .cmp(right.namespace_name())
            .then_with(|| left.key.cmp(&right.key))
    };
    let mut source_order = source.iter().collect::<Vec<_>>();
    source_order.sort_unstable_by(order);
    let mut destination_order = destination.iter().collect::<Vec<_>>();
    destination_order.sort_unstable_by(order);
    let mut sources = source_order.into_iter().peekable();
    let mut destinations = destination_order.into_iter().peekable();
    loop {
        match (sources.peek().copied(), destinations.peek().copied()) {
            (Some(source_child), Some(destination_child)) => {
                match source_child
                    .namespace_name()
                    .cmp(destination_child.namespace_name())
                {
                    std::cmp::Ordering::Less => {
                        push_source_child(&mut work, destination_root, source_child, depth, frame)?;
                        sources.next();
                    }
                    std::cmp::Ordering::Equal => {
                        push_matching_children(
                            &mut work,
                            destination_root,
                            source_child,
                            destination_child,
                            depth,
                            frame,
                        )?;
                        sources.next();
                        destinations.next();
                    }
                    std::cmp::Ordering::Greater => {
                        work.push(destination_delete_work(destination_child, depth, frame));
                        destinations.next();
                    }
                }
            }
            (Some(source_child), None) => {
                push_source_child(&mut work, destination_root, source_child, depth, frame)?;
                sources.next();
            }
            (None, Some(destination_child)) => {
                work.push(destination_delete_work(destination_child, depth, frame));
                destinations.next();
            }
            (None, None) => break,
        }
    }
    Ok(work)
}

pub(super) fn merge_transfer_children_or_stop(
    destination_root: &DavPath,
    source: &[Child],
    destination: &[Child],
    depth: usize,
    frame: usize,
    frames: &mut [Frame],
    stop: &mut Option<DavMutationStop>,
) -> Option<Vec<Work>> {
    if let Ok(work) = merge_transfer_children(destination_root, source, destination, depth, frame) {
        Some(work)
    } else {
        *stop = Some(DavMutationStop::Backend);
        propagate_frame_failure(frame, frames);
        None
    }
}

fn push_source_child(
    work: &mut Vec<Work>,
    destination_root: &DavPath,
    child: &Child,
    depth: usize,
    frame: usize,
) -> Result<(), DavPathError> {
    let destination = destination_root.join_child(&child.name, child.is_collection)?;
    if child.is_collection {
        work.push(Work::TransferDirectory {
            source: child.path.clone(),
            destination,
            depth,
            parent: Some(frame),
        });
    } else {
        work.push(Work::TransferFile {
            source: child.path.clone(),
            destination,
            depth,
            parent: Some(frame),
        });
    }
    Ok(())
}

fn push_matching_children(
    work: &mut Vec<Work>,
    destination_root: &DavPath,
    source: &Child,
    destination: &Child,
    depth: usize,
    frame: usize,
) -> Result<(), DavPathError> {
    let destination_path = destination_root.join_child(&source.name, source.is_collection)?;
    if source.is_collection {
        work.push(Work::TransferDirectory {
            source: source.path.clone(),
            destination: destination_path,
            depth,
            parent: Some(frame),
        });
    } else if destination.is_collection {
        work.push(Work::ReplaceWithFile {
            source: source.path.clone(),
            collection: destination.path.clone(),
            file: destination_path,
            depth,
            parent: Some(frame),
        });
    } else {
        work.push(Work::TransferFile {
            source: source.path.clone(),
            destination: destination_path,
            depth,
            parent: Some(frame),
        });
    }
    Ok(())
}

fn destination_delete_work(child: &Child, depth: usize, frame: usize) -> Work {
    Work::DeleteNode {
        path: child.path.clone(),
        is_collection: child.is_collection,
        role: DavMutationTargetRole::Destination,
        depth,
        parent: Some(frame),
    }
}

pub(super) fn record_directory_read_failure(
    error: DavDirectoryReadError,
    path: DavPath,
    frame: usize,
    frames: &mut [Frame],
    failures: &mut Vec<DavMutationFailure>,
    budget: &mut DavTraversalBudget,
    stop: &mut Option<DavMutationStop>,
) {
    match error {
        DavDirectoryReadError::Cancelled => *stop = Some(DavMutationStop::Cancelled),
        DavDirectoryReadError::PageLimitExceeded
        | DavDirectoryReadError::InvalidLimit
        | DavDirectoryReadError::InvalidPage(_) => {
            *stop = Some(DavMutationStop::InsufficientStorage);
        }
        DavDirectoryReadError::Backend(error) => {
            Frame::mark_failed(frames, frame);
            if let Err(error) = budget.record_failure() {
                *stop = Some(stop_from_traversal(error));
                return;
            }
            failures.push(backend_failure(path, error.kind));
        }
    }
}

pub(super) fn stop_from_traversal(error: DavTraversalError) -> DavMutationStop {
    match error.kind {
        DavTraversalErrorKind::Cancelled => DavMutationStop::Cancelled,
        DavTraversalErrorKind::InvalidLimits
        | DavTraversalErrorKind::VisitedResourceLimitExceeded
        | DavTraversalErrorKind::QueuedWorkLimitExceeded
        | DavTraversalErrorKind::FailureLimitExceeded
        | DavTraversalErrorKind::DepthLimitExceeded => DavMutationStop::InsufficientStorage,
    }
}
