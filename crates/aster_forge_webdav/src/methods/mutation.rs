//! Bounded recursive COPY, MOVE, and DELETE execution.

use http::StatusCode;

use crate::wire::response::{no_store_empty_response, xml_document_response};
use crate::{
    methods::resource::{
        DavMutationFailure, delete_success_response, mutation_multistatus_response_with_limits,
        mutation_success_response, same_resource_path,
    },
    methods::traversal::{DavDirectoryPageLimits, DavTraversalLimits},
    path::DavPath,
    ports::backend::{DavBackendErrorKind, DavLockRefusal, DavResourceKind},
    wire::headers::{DavOverwrite, DavTreeDepth},
    wire::multistatus::DavMultiStatusError,
    wire::response::DavResponse,
    wire::xml::DavXmlError,
    wire::xml::response::dav_error_element,
};

mod children;
mod executor;
mod tree;

pub use executor::execute_recursive_mutation;
pub use tree::{DavTreeTransfer, DavTreeTransferOutcome};

/// Recursive mutation selected by the request method.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DavMutationOperation {
    /// Recursive `COPY` of the source tree onto the destination.
    Copy,
    /// Recursive `MOVE`; a completed transfer is followed by source removal.
    Move,
    /// Recursive `DELETE` of the target tree.
    Delete,
}

/// Product mutation performed by one authoritative commit.
///
/// Each step checks the locks of its own targets in its transaction, with one
/// [`blocking_lock`](crate::ports::credential::DavMutationCredentials::blocking_lock) call for each, at
/// [`DavTreeDepth::Zero`], because members have their own steps:
///
/// | Step | Targets |
/// |---|---|
/// | `CopyFile` | an existing destination; the destination's parent |
/// | `MoveFile` | the source; its parent; destination as for `CopyFile` |
/// | `PrepareCollection` | destination as for `CopyFile`; for a MOVE also the source |
/// | `DeleteFile`, `DeleteCollection` | the resource; its parent |
///
/// A transfer step whose destination resolves, in the transaction, to its own source or to a
/// collection that contains it fails with 403 and writes nothing, however the two paths are
/// spelled. The one exception is `MoveFile` onto the file itself under another spelling. It renames
/// the file in place, by the rules for such a MOVE in [`DavMutationPort::transfer_tree`].
///
/// `PrepareCollection` of a MOVE fails the same way if its destination is inside its source. For a
/// COPY it must not: a `Depth: 0` COPY of `/a/` to `/a/x/` is valid, because it copies no members
/// (RFC 4918 §9.8.3), and the step does not know the depth. A COPY with members has already been
/// through `transfer_tree`, which refuses it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DavMutationStepKind {
    /// Create or overwrite the destination file from the source file.
    CopyFile,
    /// Transfer the file and remove the source in one commit.
    MoveFile,
    /// Create the destination collection before its children are transferred.
    ///
    /// An existing destination collection stays, with the locks rooted at it (RFC 4918 §7.6), but
    /// it ends with the dead properties of the source and no others: the step removes the
    /// destination's own before it copies the source's. RFC 4918 §9.8.4 and §9.9.3 delete the
    /// destination first, and RFC 3253 §1.7 updates it instead, "to have the content and dead
    /// properties" of the source; both leave none of the old ones.
    PrepareCollection,
    /// Remove one file resource.
    DeleteFile,
    /// Remove the collection itself after its children are gone.
    ///
    /// Only an empty collection is removed. A member that another request added meanwhile had no
    /// step of its own, so nobody checked its locks or meant to delete it. The step then fails with
    /// 409 and removes nothing, and the ancestors stay too (RFC 4918 §9.6.1). The backend decides
    /// "empty" in the transaction, by the identity the path resolves to and under the lock that
    /// creating a member takes. Dead properties and locks of the collection are not members.
    DeleteCollection,
}

/// Role of the resource modified by a mutation step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DavMutationTargetRole {
    /// Resource on the source side of the operation.
    Source,
    /// Resource on the destination side of the operation.
    Destination,
}

/// One product-authoritative mutation step.
///
/// The product port must perform the resource write, transactional lock revalidation, rooted-lock
/// cleanup or destination-lock rebinding, and derived lock-state synchronization in one commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DavMutationCommand {
    /// Recursive operation this step belongs to.
    pub operation: DavMutationOperation,
    /// Product mutation the commit must perform.
    pub step: DavMutationStepKind,
    /// Which side of the operation the step's resource belongs to.
    pub role: DavMutationTargetRole,
    /// Source path the step reads from or removes.
    pub source: DavPath,
    /// Destination path for transfer steps; `None` for deletions.
    pub destination: Option<DavPath>,
    /// Whether a transfer step may replace an existing destination. With
    /// [`DavOverwrite::Forbidden`] and a destination that exists in the transaction, the step fails
    /// with 412 (RFC 4918 §9.8.4).
    pub overwrite: DavOverwrite,
}

/// Typed failure returned by the authoritative product mutation port.
///
/// The executor reports a failure under the URL of the side it belongs to, as
/// [RFC 4918 §9.8.5](https://www.rfc-editor.org/rfc/rfc4918#section-9.8.5) and
/// [§9.9.4](https://www.rfc-editor.org/rfc/rfc4918#section-9.9.4) ask: "if a source resource was
/// locked and could not be moved, then the source resource URL appears with the 423 (Locked)
/// status", and a locked destination appears under its destination URL. A parent belongs to the
/// side of its member. A deletion has one resource. For [`DavMutationPort::transfer_tree`], the
/// sides are the two roots of the transfer.
///
/// A lock names its side itself: Forge reads it from the resource whose check the refusal came
/// from, so a backend reports the refusal its lock check returned and nothing else. A status names its side with a
/// [`DavMutationTargetRole`], because only the backend knows which resource it failed on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DavMutationStepError {
    /// The request does not satisfy a lock that protects a resource of the step.
    ///
    /// The side is the one whose check the lock refused ([`DavLockRefusal::checked`]), not the one
    /// the lock's geometry suggests: a shared lock can be cleared on one side by the requester's
    /// own lock and refuse on the other (§6.2). A COPY changes only its destination side (§9.8), so
    /// every lock of a COPY step is the destination's. For a MOVE, a refusal checked at the source
    /// or at its parent (which loses a member, §7.4) is the source's, any other the destination's.
    Locked(DavLockRefusal),
    /// The step would exceed the principal's storage quota: 507 with `DAV:quota-not-exceeded`
    /// ([RFC 4331 §6](https://www.rfc-editor.org/rfc/rfc4331#section-6) names COPY and MOVE).
    QuotaExceeded {
        /// Side of the step whose resource would exceed the quota.
        role: DavMutationTargetRole,
    },
    /// The commit failed with a concrete resource status. A quota refusal is
    /// [`Self::QuotaExceeded`] instead: a `Status` of 507 carries no `DAV:quota-not-exceeded`, so
    /// it is the plain 507 of a [`DavBackendErrorKind::StorageLimit`].
    Status {
        /// Side of the step whose resource failed.
        role: DavMutationTargetRole,
        /// HTTP status describing the resource-level failure.
        status: u16,
    },
}

impl DavMutationStepError {
    /// Creates a status failure of the resource on the `role` side. A backend failure goes through
    /// [`Self::from_backend`], which keeps the RFC 4331 precondition of a quota refusal and
    /// answers a [`DavBackendErrorKind::StorageLimit`] with a plain 507.
    #[must_use]
    pub const fn status(role: DavMutationTargetRole, status: u16) -> Self {
        Self::Status { role, status }
    }

    /// Creates an unclassified internal-server failure of the resource on the `role` side.
    #[must_use]
    pub const fn backend(role: DavMutationTargetRole) -> Self {
        Self::status(role, StatusCode::INTERNAL_SERVER_ERROR.as_u16())
    }

    /// Maps one typed backend failure of the resource on the `role` side to its canonical status.
    #[must_use]
    pub const fn from_backend(
        role: DavMutationTargetRole,
        error: &crate::ports::backend::DavBackendError,
    ) -> Self {
        match error.kind {
            DavBackendErrorKind::QuotaExceeded => Self::QuotaExceeded { role },
            kind @ (DavBackendErrorKind::NotFound
            | DavBackendErrorKind::Forbidden
            | DavBackendErrorKind::Conflict
            | DavBackendErrorKind::AlreadyExists
            | DavBackendErrorKind::StorageLimit
            | DavBackendErrorKind::PayloadTooLarge
            | DavBackendErrorKind::InvalidInput
            | DavBackendErrorKind::Unsupported
            | DavBackendErrorKind::Internal) => Self::status(role, backend_status(kind).as_u16()),
        }
    }

    /// The failure of a step of `operation`, reported under the URL of its side.
    fn into_failure(
        self,
        operation: DavMutationOperation,
        source: &DavPath,
        destination: Option<&DavPath>,
    ) -> DavMutationFailure {
        let path = |role| match (role, destination) {
            (DavMutationTargetRole::Destination, Some(destination)) => destination.clone(),
            _ => source.clone(),
        };
        match self {
            Self::Locked(refusal) => {
                let role = lock_side(operation, &refusal, source);
                match refusal {
                    DavLockRefusal::TokenNotSubmitted { lock_root, .. } => {
                        DavMutationFailure::locked(path(role), lock_root)
                    }
                    DavLockRefusal::NotUsable { .. } => {
                        DavMutationFailure::status(path(role), StatusCode::LOCKED.as_u16())
                    }
                }
            }
            Self::QuotaExceeded { role } => DavMutationFailure::quota_exceeded(path(role)),
            Self::Status { role, status } => DavMutationFailure::status(path(role), status),
        }
    }
}

/// The side of a step whose check a lock refused; see [`DavMutationStepError::Locked`].
fn lock_side(
    operation: DavMutationOperation,
    refusal: &DavLockRefusal,
    source: &DavPath,
) -> DavMutationTargetRole {
    let checked = refusal.checked().segments().collect::<Vec<_>>();
    let source = source.segments().collect::<Vec<_>>();
    // The source side of a MOVE is the source and its parent, which loses a member (RFC 4918
    // §7.4). A rename within one collection checks that parent for both sides; it is the source's.
    let source_side = checked == source
        || source
            .split_last()
            .is_some_and(|(_, parent)| parent == checked.as_slice());
    match operation {
        DavMutationOperation::Delete => DavMutationTargetRole::Source,
        DavMutationOperation::Move if source_side => DavMutationTargetRole::Source,
        DavMutationOperation::Copy | DavMutationOperation::Move => {
            DavMutationTargetRole::Destination
        }
    }
}

/// The failure of `path` that a typed backend failure becomes: a quota refusal keeps its
/// `DAV:quota-not-exceeded` precondition ([RFC 4331 §6](https://www.rfc-editor.org/rfc/rfc4331#section-6)),
/// any other kind is its canonical status.
fn backend_failure(path: DavPath, kind: DavBackendErrorKind) -> DavMutationFailure {
    match kind {
        DavBackendErrorKind::QuotaExceeded => DavMutationFailure::quota_exceeded(path),
        kind @ (DavBackendErrorKind::NotFound
        | DavBackendErrorKind::Forbidden
        | DavBackendErrorKind::Conflict
        | DavBackendErrorKind::AlreadyExists
        | DavBackendErrorKind::StorageLimit
        | DavBackendErrorKind::PayloadTooLarge
        | DavBackendErrorKind::InvalidInput
        | DavBackendErrorKind::Unsupported
        | DavBackendErrorKind::Internal) => {
            DavMutationFailure::status(path, backend_status(kind).as_u16())
        }
    }
}

/// The canonical resource status of a typed backend failure.
const fn backend_status(kind: DavBackendErrorKind) -> StatusCode {
    match kind {
        DavBackendErrorKind::NotFound => StatusCode::NOT_FOUND,
        DavBackendErrorKind::Forbidden => StatusCode::FORBIDDEN,
        DavBackendErrorKind::Conflict | DavBackendErrorKind::AlreadyExists => StatusCode::CONFLICT,
        DavBackendErrorKind::QuotaExceeded | DavBackendErrorKind::StorageLimit => {
            StatusCode::INSUFFICIENT_STORAGE
        }
        DavBackendErrorKind::PayloadTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
        DavBackendErrorKind::InvalidInput => StatusCode::BAD_REQUEST,
        DavBackendErrorKind::Unsupported => StatusCode::METHOD_NOT_ALLOWED,
        DavBackendErrorKind::Internal => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

/// Product port for atomic mutations: one whole tree, or one step of it.
///
/// Forge deliberately does not expose a transaction type. The implementation owns its writer
/// transaction and returns only after commit succeeds.
pub trait DavMutationPort: Send + Sync {
    /// Transfers a whole tree in one commit, or declines without having written anything.
    ///
    /// The executor calls this at most once, before any [`Self::execute`]. Only
    /// [`DavTreeTransferOutcome::Declined`] continues node by node.
    ///
    /// **An implementation decides before its first write to the tree.** It locks and checks
    /// everything the transfer needs, then either declines, rolling back, or performs the
    /// transfer.
    ///
    /// The order matters. After its authorization checks (RFC 4918 §10.6), and before any reason to
    /// decline, the implementation returns an error:
    ///
    /// - 403 if the destination contains the source, or if a COPY's destination is the source.
    ///   Replacing it would delete the source;
    /// - 403 if the destination is inside the source: its parent is the source collection or
    ///   anything below it. A MOVE would cut the tree off from the root, as a cycle of collections,
    ///   and a COPY would copy its own result (§9.8.3 warns of infinite recursion);
    /// - 412 if `overwrite` is [`DavOverwrite::Forbidden`] and the destination exists.
    ///
    /// The planner has compared the two paths as text, which misses a backend that resolves `/A/`
    /// and `/a/`, or two Unicode forms of a name, to one resource. So the implementation decides
    /// the 403s by the identities it resolved in the transaction, under locks that keep the
    /// ancestors of the destination in place until it commits. **This holds for a backend that
    /// declines every transfer too**: the steps that follow see one member at a time and cannot
    /// tell that they delete the source or copy into it.
    ///
    /// A MOVE whose destination is the source itself under another spelling, such as `/a/` to `/A/`
    /// where the backend ignores case, is a rename in place:
    ///
    /// - The resource keeps its identity, with everything attached to it. Nothing is deleted.
    /// - The destination counts as unmapped, as
    ///   [`plan_copy_move_request`](crate::methods::resource::plan_copy_move_request) describes. `overwrite` does not
    ///   matter, and the result is `Committed { replaced: false }`, 201.
    /// - The locks of the source and of its parent must be satisfied. The transfer is never
    ///   declined, because the steps would see one collection on both sides. A lock that is not
    ///   satisfied is an error.
    /// - Locks rooted in the moved tree are deleted, as for any MOVE. They do not move with the
    ///   resource (§7.6), and their root URL is no longer the resource's (§6.1). Locks on
    ///   collections above it stay and still cover it.
    ///
    /// Otherwise it declines when:
    ///
    /// - the request does not satisfy a lock, or a member cannot be transferred for another reason.
    ///   RFC 4918 §9.8.3 and §9.9.2 then require a 207 that names the member, and recommend
    ///   finishing the rest, which is what per-node execution does;
    /// - a lock is rooted below an existing destination. §7.6 keeps such a lock for the resource
    ///   that arrives at its URL;
    /// - a COPY would overwrite a collection, because RFC 3253 §1.7 updates existing resources
    ///   instead of deleting them;
    /// - the tree is too large for one transaction, or the backend has no tree operation.
    ///
    /// A committed MOVE follows the same rules as the steps it replaces. It deletes the replaced
    /// destination (§9.9.3) and the locks rooted in the source tree (§7.6), keeps locks rooted at
    /// the destination, and carries dead properties along (§9.9.1). `Last-Modified` at a
    /// destination URL never goes back (§8.8), so the files of a moved tree need a new one.
    ///
    /// # Errors
    ///
    /// An error is final: no step runs after it. A commit whose outcome is unknown is an error,
    /// never `Declined`, because per-node execution could then apply the transfer twice.
    fn transfer_tree(
        &self,
        transfer: DavTreeTransfer<'_>,
    ) -> impl Future<Output = Result<DavTreeTransferOutcome, DavMutationStepError>> + Send;

    /// Executes one authoritative mutation step as a single commit.
    ///
    /// # Errors
    ///
    /// Returns a typed resource-level failure when the commit cannot be performed.
    fn execute(
        &self,
        command: DavMutationCommand,
    ) -> impl Future<Output = Result<(), DavMutationStepError>> + Send;
}

/// Hard limits for one recursive mutation execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DavMutationExecutorLimits {
    /// Traversal budget shared by the whole execution.
    pub traversal: DavTraversalLimits,
    /// Bounds applied to each backend directory-page read.
    pub directory_pages: DavDirectoryPageLimits,
    /// Entries requested per page read.
    pub directory_page_entries: usize,
    /// Upper bound on children buffered for one collection.
    pub maximum_directory_entries: usize,
}

impl DavMutationExecutorLimits {
    /// Creates limits with all four independent bounds supplied explicitly.
    #[must_use]
    pub const fn new(
        traversal: DavTraversalLimits,
        directory_pages: DavDirectoryPageLimits,
        directory_page_entries: usize,
        maximum_directory_entries: usize,
    ) -> Self {
        Self {
            traversal,
            directory_pages,
            directory_page_entries,
            maximum_directory_entries,
        }
    }
}

/// Input for one recursive mutation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DavMutationRequest {
    /// Recursive operation to execute.
    pub operation: DavMutationOperation,
    /// Request target on the source side.
    pub source: DavPath,
    /// Protocol-visible kind of the source resource.
    pub source_kind: DavResourceKind,
    /// Destination path for `COPY` and `MOVE`; `None` for `DELETE`.
    pub destination: Option<DavPath>,
    /// Protocol-visible kind of the existing destination resource, when known.
    pub destination_kind: Option<DavResourceKind>,
    /// Whether the destination resource already exists before execution.
    pub destination_existed: bool,
    /// Whether the request may replace an existing destination (RFC 4918 §10.6). The planner has
    /// already rejected a destination it saw. Tree transfers and steps check again when they write,
    /// and with [`DavOverwrite::Forbidden`] no member of the destination is deleted.
    pub overwrite: DavOverwrite,
    /// Whether a collection's members are transferred too. `Zero` is valid only for COPY, which
    /// then creates the destination collection with the source's properties and none of its
    /// members (RFC 4918 §9.8.3); a MOVE or DELETE of a collection is always `Infinity`. A file has
    /// no members, and either value transfers it alone.
    pub depth: DavTreeDepth,
}

/// Terminal reason when bounded execution stops before draining its work queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DavMutationStop {
    /// Cancellation checkpoint fired before the queue drained.
    Cancelled,
    /// A storage, limit, or budget bound made further progress impossible.
    InsufficientStorage,
    /// An unclassified backend failure stopped the execution.
    Backend,
}

/// Complete or partial result of recursive mutation execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DavMutationOutcome {
    /// Recursive operation that was executed.
    pub operation: DavMutationOperation,
    /// Path the top-level status is reported against: the destination of a COPY or MOVE, the
    /// resource of a DELETE.
    pub request_target: DavPath,
    /// The Request-URI: the source of a COPY or MOVE, the resource of a DELETE. A single failure
    /// here or at `request_target`, with nothing committed, is the status of the whole request
    /// (RFC 4918 §9.8.5, §9.9.4).
    pub source: DavPath,
    /// Whether the destination existed before execution, as a committed tree transfer saw it.
    pub destination_existed: bool,
    /// Per-resource failures recorded while eligible siblings continued.
    pub failures: Vec<DavMutationFailure>,
    /// Terminal reason when execution stopped before draining its work queue.
    pub stop: Option<DavMutationStop>,
    /// Traversal progress observed by the budget.
    pub progress: crate::methods::traversal::DavTraversalProgress,
}

impl DavMutationOutcome {
    /// Reports whether every step committed and no stop condition was reached.
    #[must_use]
    pub fn is_complete_success(&self) -> bool {
        self.failures.is_empty() && self.stop.is_none()
    }
}

#[derive(Debug, Clone)]
struct Child {
    name: bytes::Bytes,
    key: bytes::Bytes,
    path: DavPath,
    is_collection: bool,
}

impl Child {
    fn namespace_name(&self) -> &[u8] {
        &self.name
    }
}

#[derive(Debug, Clone)]
enum Work {
    TransferDirectory {
        source: DavPath,
        destination: DavPath,
        depth: usize,
        parent: Option<FrameId>,
    },
    TransferFile {
        source: DavPath,
        destination: DavPath,
        depth: usize,
        parent: Option<FrameId>,
    },
    /// RFC 4918 §9.8.4 and §9.9.3: `Overwrite: T` deletes the destination `collection`, then
    /// the source file is transferred to `file`, the same member's non-collection path.
    ReplaceWithFile {
        source: DavPath,
        collection: DavPath,
        file: DavPath,
        depth: usize,
        parent: Option<FrameId>,
    },
    DeleteNode {
        path: DavPath,
        is_collection: bool,
        role: DavMutationTargetRole,
        depth: usize,
        parent: Option<FrameId>,
    },
    FinalizeTransfer {
        source: DavPath,
        frame: FrameId,
    },
    FinalizeFileReplacement {
        source: DavPath,
        file: DavPath,
        depth: usize,
        frame: FrameId,
    },
    FinalizeDelete {
        path: DavPath,
        role: DavMutationTargetRole,
        frame: FrameId,
    },
}

/// One collection level of a recursive mutation.
#[derive(Debug, Clone, Copy)]
struct Frame {
    parent: Option<FrameId>,
    failed: bool,
}

/// The id of a [`Frame`], made only by [`Frames::push`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FrameId(usize);

/// The frames of one recursive mutation. They are only appended, and an id is only made by
/// [`Self::push`], so every id the work queue holds names a frame of this arena.
#[derive(Debug, Default)]
struct Frames(Vec<Frame>);

impl Frames {
    /// Adds a frame below `parent` and returns its id.
    fn push(&mut self, parent: Option<FrameId>) -> FrameId {
        let id = FrameId(self.0.len());
        self.0.push(Frame {
            parent,
            failed: false,
        });
        id
    }

    /// Whether frame `id` has failed. An id from another arena counts as failed, so a step
    /// never runs on a state it cannot see.
    fn failed(&self, id: FrameId) -> bool {
        self.0.get(id.0).is_none_or(|frame| frame.failed)
    }

    /// Marks frame `id` failed.
    fn mark_failed(&mut self, id: FrameId) {
        if let Some(frame) = self.0.get_mut(id.0) {
            frame.failed = true;
        }
    }

    /// The parent of frame `id`.
    fn parent(&self, id: FrameId) -> Option<FrameId> {
        self.0.get(id.0).and_then(|frame| frame.parent)
    }
}

/// Composes the canonical response for a recursive mutation outcome.
///
/// # Errors
///
/// Returns a Multi-Status serialization error when accumulated failures exceed response limits.
pub fn mutation_outcome_response(
    prefix: &str,
    outcome: &DavMutationOutcome,
    limits: crate::wire::multistatus::DavMultiStatusLimits,
) -> Result<DavResponse, DavMutationComposeError> {
    let stop_status = outcome.stop.map(stop_status);
    let partial_execution = outcome.progress.completed_mutations != 0;
    if !partial_execution
        && outcome.stop.is_none()
        && let [failure] = outcome.failures.as_slice()
        && [&outcome.request_target, &outcome.source]
            .iter()
            .any(|path| same_resource_path(failure.path().as_str(), path.as_str()))
    {
        return direct_failure_response(prefix, failure);
    }
    if !outcome.failures.is_empty() || stop_status.is_some_and(|_| partial_execution) {
        let mut failures = outcome.failures.clone();
        if let Some(status) = stop_status
            && !failures.iter().any(|failure| {
                failure.path() == &outcome.request_target
                    && failure.status_code() == status.as_u16()
            })
        {
            failures.push(DavMutationFailure::status(
                outcome.request_target.clone(),
                status.as_u16(),
            ));
        }
        return mutation_multistatus_response_with_limits(prefix, &failures, limits)
            .map_err(Into::into);
    }
    if let Some(status) = stop_status {
        return Ok(DavResponse::empty(status));
    }
    Ok(match outcome.operation {
        DavMutationOperation::Delete => delete_success_response(),
        DavMutationOperation::Copy | DavMutationOperation::Move => {
            mutation_success_response(outcome.destination_existed)
        }
    })
}

fn stop_status(stop: DavMutationStop) -> StatusCode {
    match stop {
        DavMutationStop::Cancelled => StatusCode::SERVICE_UNAVAILABLE,
        DavMutationStop::Backend => StatusCode::INTERNAL_SERVER_ERROR,
        DavMutationStop::InsufficientStorage => StatusCode::INSUFFICIENT_STORAGE,
    }
}

fn direct_failure_response(
    prefix: &str,
    failure: &DavMutationFailure,
) -> Result<DavResponse, DavMutationComposeError> {
    let status =
        StatusCode::from_u16(failure.status_code()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    match failure.error_condition(prefix) {
        Some(condition) => {
            xml_document_response(status, &dav_error_element(&condition)).map_err(Into::into)
        }
        None => Ok(no_store_empty_response(status)),
    }
}

/// Failure while composing the final recursive mutation response.
#[derive(Debug, thiserror::Error)]
pub enum DavMutationComposeError {
    /// Failure Multi-Status exceeded its composition limits.
    #[error("failed to compose mutation Multi-Status response")]
    MultiStatus(#[from] DavMultiStatusError),
    /// DAV error body encoding failed.
    #[error("failed to compose mutation DAV error response")]
    Xml(#[from] DavXmlError),
}

#[cfg(test)]
mod tests {
    use super::children::merge_transfer_children_or_stop;
    use super::*;

    #[test]
    fn invalid_private_child_state_stops_transfer_merge() {
        let source = Child {
            name: bytes::Bytes::from_static(b"invalid/name"),
            key: bytes::Bytes::from_static(b"source-key"),
            path: DavPath::new("/source/item").unwrap(),
            is_collection: false,
        };
        let destination = Child {
            name: bytes::Bytes::from_static(b"invalid/name"),
            key: bytes::Bytes::from_static(b"destination-key"),
            path: DavPath::new("/destination/item").unwrap(),
            is_collection: false,
        };
        let mut frames = Frames::default();
        let frame = frames.push(None);
        let mut stop = None;

        let work = merge_transfer_children_or_stop(
            &DavPath::new("/destination/").unwrap(),
            &[source],
            &[destination],
            1,
            frame,
            &mut frames,
            &mut stop,
        );

        assert!(work.is_none());
        assert_eq!(stop, Some(DavMutationStop::Backend));
    }
}
