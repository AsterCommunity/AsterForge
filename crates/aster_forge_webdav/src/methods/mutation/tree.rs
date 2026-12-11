//! The whole-tree attempt that precedes per-node execution of a COPY or MOVE.

use crate::{
    methods::resource::DavCopyMoveMethod,
    path::DavPath,
    wire::headers::{DavOverwrite, DavTreeDepth},
};
use aster_forge_utils::http_validators::Existence;

use super::{DavMutationOperation, Work};

/// A COPY or MOVE in which the source or the replaced destination is a collection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DavTreeTransfer<'a> {
    /// Requested method. A MOVE removes the source in the same commit.
    pub method: DavCopyMoveMethod,
    /// Root of the source tree, or the file that replaces a collection.
    pub source: &'a DavPath,
    /// Destination of the source itself. An error of
    /// [`DavMutationPort::transfer_tree`](crate::methods::mutation::DavMutationPort::transfer_tree) is reported under
    /// this path or `source`, by the side it names.
    pub destination: &'a DavPath,
    /// RFC 4918 §9.8.4 and §10.6: with [`DavOverwrite::Forbidden`] and a destination that exists
    /// inside the transaction, the transfer fails with 412.
    pub overwrite: DavOverwrite,
}

/// Result of a whole-tree attempt that did not fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DavTreeTransferOutcome {
    /// The complete transfer committed.
    Committed {
        /// Whether the destination existed before the transfer: `Exists` (the transfer replaced
        /// it) is 204, `Missing` is 201 (RFC 4918 §9.8.5 and §9.9.4).
        destination_before: Existence,
    },
    /// Nothing was written, and the transfer runs node by node instead.
    Declined,
}

/// The tree transfer that does all the work `root` starts, if there is one.
pub(super) fn tree_transfer(
    operation: DavMutationOperation,
    root: &Work,
    depth: DavTreeDepth,
    overwrite: DavOverwrite,
) -> Option<DavTreeTransfer<'_>> {
    let method = match operation {
        DavMutationOperation::Copy => DavCopyMoveMethod::Copy,
        DavMutationOperation::Move => DavCopyMoveMethod::Move,
        DavMutationOperation::Delete => return None,
    };
    let (source, destination) = match root {
        // RFC 4918 §9.8.3: a `Depth: 0` COPY of a collection leaves its members alone.
        Work::TransferDirectory {
            source,
            destination,
            ..
        } if depth == DavTreeDepth::Infinity => (source, destination),
        Work::ReplaceWithFile { source, file, .. } => (source, file),
        Work::TransferDirectory { .. }
        | Work::TransferFile { .. }
        | Work::DeleteNode { .. }
        | Work::FinalizeTransfer { .. }
        | Work::FinalizeFileReplacement { .. }
        | Work::FinalizeDelete { .. } => return None,
    };
    Some(DavTreeTransfer {
        method,
        source,
        destination,
        overwrite,
    })
}
