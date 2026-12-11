//! Directory reads and child scheduling for the recursive mutation executor.

use crate::ports::backend::DavResourceKind;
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

use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use aster_forge_logging::{debug, warn};

use super::executor::propagate_frame_failure;
use super::{
    Child, DavMutationExecutorLimits, DavMutationStop, DavMutationTargetRole, FrameId, Frames,
    Work, backend_failure,
};

/// Why the members of one collection could not be read.
#[derive(Debug)]
pub(super) enum ChildReadError {
    /// Listing the collection failed.
    Page(DavDirectoryReadError),
    /// The backend listed a member whose name no path accepts (empty, `.`, `..`, a path
    /// separator, or not UTF-8): the backend's own failure.
    InvalidChildName(DavPathError),
}

impl From<DavDirectoryReadError> for ChildReadError {
    fn from(error: DavDirectoryReadError) -> Self {
        Self::Page(error)
    }
}

impl From<DavBackendError> for ChildReadError {
    fn from(error: DavBackendError) -> Self {
        Self::Page(error.into())
    }
}

pub(super) async fn read_children<E: DavDirectoryEnumerator, C: DavCancellation>(
    enumerator: &E,
    path: &DavPath,
    cancellation: &C,
    limits: DavMutationExecutorLimits,
) -> Result<Vec<Child>, ChildReadError> {
    if cancellation.is_cancelled() {
        return Err(DavDirectoryReadError::Cancelled.into());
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
            return Err(DavDirectoryReadError::PageLimitExceeded.into());
        }
        for entry in page.entries {
            let kind = if entry.metadata().is_dir() {
                DavResourceKind::Collection
            } else {
                DavResourceKind::File
            };
            let name = bytes::Bytes::copy_from_slice(entry.name());
            let child_path = path
                .join_child(&name, kind)
                .map_err(ChildReadError::InvalidChildName)?;
            children.push(Child {
                name,
                key: bytes::Bytes::copy_from_slice(entry.stable_key()),
                path: child_path,
                kind,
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
    frame: FrameId,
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
    frame: FrameId,
    frames: &mut Frames,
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
    frame: FrameId,
) -> Result<(), DavPathError> {
    let destination = destination_root.join_child(&child.name, child.kind)?;
    if child.kind == DavResourceKind::Collection {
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
    frame: FrameId,
) -> Result<(), DavPathError> {
    let destination_path = destination_root.join_child(&source.name, source.kind)?;
    if source.kind == DavResourceKind::Collection {
        work.push(Work::TransferDirectory {
            source: source.path.clone(),
            destination: destination_path,
            depth,
            parent: Some(frame),
        });
    } else if destination.kind == DavResourceKind::Collection {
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

fn destination_delete_work(child: &Child, depth: usize, frame: FrameId) -> Work {
    Work::DeleteNode {
        path: child.path.clone(),
        kind: child.kind,
        role: DavMutationTargetRole::Destination,
        depth,
        parent: Some(frame),
    }
}

pub(super) fn record_directory_read_failure(
    error: ChildReadError,
    path: DavPath,
    frame: FrameId,
    frames: &mut Frames,
    failures: &mut Vec<DavMutationFailure>,
    budget: &mut DavTraversalBudget,
    stop: &mut Option<DavMutationStop>,
) {
    let kind = match error {
        ChildReadError::Page(DavDirectoryReadError::Cancelled) => {
            *stop = Some(DavMutationStop::Cancelled);
            return;
        }
        ChildReadError::Page(
            DavDirectoryReadError::PageLimitExceeded
            | DavDirectoryReadError::InvalidLimit
            | DavDirectoryReadError::InvalidPage(_),
        ) => {
            *stop = Some(DavMutationStop::InsufficientStorage);
            return;
        }
        ChildReadError::Page(DavDirectoryReadError::Backend(error)) => error.kind,
        ChildReadError::InvalidChildName(error) => {
            // The backend broke its contract; the rule names no member, so it is safe to log.
            if INVALID_NAME_WARNINGS.due(Instant::now()) {
                warn!(
                    error = &error as &dyn std::error::Error,
                    "a backend listed a collection member whose name no WebDAV path accepts; the \
                     collection answers 500"
                );
            } else {
                debug!(
                    error = &error as &dyn std::error::Error,
                    "a backend listed a collection member whose name no WebDAV path accepts"
                );
            }
            DavBackendErrorKind::Internal
        }
    };
    frames.mark_failed(frame);
    if let Err(error) = budget.record_failure() {
        *stop = Some(stop_from_traversal(error));
        return;
    }
    failures.push(backend_failure(path, kind));
}

/// A backend that lists an invalid member name keeps listing it on every walk of the collection,
/// so the log gets at most one WARN per [`WarnWindow::PERIOD`] for it, and DEBUG in between. The
/// window re-arms, so a backend that is still broken an hour later warns again, unlike a one-way
/// switch that would stay silent for the rest of the process.
static INVALID_NAME_WARNINGS: WarnWindow = WarnWindow::new();

/// At most one `true` per [`Self::PERIOD`] of the monotonic clock.
struct WarnWindow {
    last: Mutex<Option<Instant>>,
}

impl WarnWindow {
    /// How long a WARN silences the next ones.
    const PERIOD: Duration = Duration::from_hours(1);

    const fn new() -> Self {
        Self {
            last: Mutex::new(None),
        }
    }

    /// Whether an occurrence at `now` is logged at WARN (`true`) or DEBUG (`false`).
    fn due(&self, now: Instant) -> bool {
        // A poisoned lock only means another thread panicked while it held the timestamp,
        // which stays valid.
        let mut last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
        let due = last.is_none_or(|warned| now.saturating_duration_since(warned) >= Self::PERIOD);
        if due {
            *last = Some(now);
        }
        due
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

#[cfg(test)]
mod tests;
