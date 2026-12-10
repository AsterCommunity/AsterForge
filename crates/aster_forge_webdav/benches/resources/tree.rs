//! A namespace generated page by page, and PROPFIND and COPY/MOVE/DELETE over it.

use std::future::Future;
use std::io;

use aster_forge_webdav::discovery::capability::DavResourceState;
use aster_forge_webdav::methods::mutation::{
    DavMutationCommand, DavMutationExecutorLimits, DavMutationOperation, DavMutationPort,
    DavMutationRequest, DavMutationStepError, DavTreeTransfer, DavTreeTransferOutcome,
    execute_recursive_mutation,
};
use aster_forge_webdav::methods::property::{
    DavActiveLocks, DavLivePropertyValueSnapshot, DavPropertyMaterializationLimits,
    build_live_propfind_item,
};
use aster_forge_webdav::methods::traversal::{
    DavDirectoryPageLimits, DavDirectoryPageState, DavNeverCancelled, DavTraversalLimits,
    read_next_directory_page,
};
use aster_forge_webdav::path::DavPath;
use aster_forge_webdav::ports::backend::{
    DavBackendError, DavDirectoryEntry, DavDirectoryEnumerator, DavDirectoryPage,
    DavDirectoryPageRequest, DavLock, DavResolve, DavResolveError, DavResourceKind,
};
use aster_forge_webdav::wire::headers::{DavOverwrite, DavTreeDepth};
use aster_forge_webdav::wire::multistatus::{DavMultiStatusLimits, DavMultiStatusWriter};
use aster_forge_webdav::wire::xml::DavPropfindRequest;

use crate::backend::{Calls, Counters, Meta, NOW, Sink, Target, bump, run, snapshot};

// --- A namespace generated page by page ------------------------------------------------------

/// A tree of `/root/`: `collections` collections of `files` files each, plus `files` files at
/// the root. Pages are built on demand, as a product reads them from its store.
pub(super) struct Tree {
    pub(super) collections: usize,
    pub(super) files: usize,
    pub(super) sink: Sink,
}

#[derive(Clone)]
pub(super) struct Entry {
    pub(super) name: Vec<u8>,
    pub(super) meta: Meta,
}

impl DavDirectoryEntry for Entry {
    type Metadata = Meta;

    fn name(&self) -> &[u8] {
        &self.name
    }

    fn metadata(&self) -> &Meta {
        &self.meta
    }
}

impl Tree {
    fn members(&self, path: &str) -> usize {
        if path == "/root/" {
            self.collections + self.files
        } else if path.starts_with("/root/c") {
            self.files
        } else {
            0
        }
    }

    fn entry(&self, path: &str, index: usize) -> Entry {
        let collection = path == "/root/" && index < self.collections;
        let name = if collection {
            format!("c{index:06}")
        } else {
            format!("f{index:06}")
        };
        Entry {
            name: name.into_bytes(),
            meta: Meta {
                collection,
                length: if collection { 0 } else { 4096 },
            },
        }
    }
}

impl DavResolve for Tree {
    type Target = Target;

    fn resolve<'a>(
        &'a self,
        path: &'a DavPath,
    ) -> impl Future<Output = Result<Target, DavResolveError>> + Send + 'a {
        bump(&self.sink.counters.resolve);
        std::future::ready(Ok(Target(path.clone())))
    }
}

impl DavDirectoryEnumerator for Tree {
    type Cursor = usize;
    type Entry = Entry;

    fn read_directory_page<'a>(
        &'a self,
        request: DavDirectoryPageRequest<'a, Target, usize>,
    ) -> impl Future<Output = Result<DavDirectoryPage<Entry, usize>, DavBackendError>> + Send + 'a
    {
        bump(&self.sink.counters.pages);
        let path = request.collection.0.as_str();
        let total = self.members(path);
        let start = request.cursor.copied().unwrap_or(0);
        let end = start.saturating_add(request.maximum_entries).min(total);
        let entries = (start..end).map(|index| self.entry(path, index)).collect();
        std::future::ready(Ok(DavDirectoryPage {
            entries,
            next_cursor: (end < total).then_some(end),
        }))
    }
}

// --- PROPFIND --------------------------------------------------------------------------------

/// One resource's PROPFIND values, with `locks` on it.
pub(super) struct Values {
    pub(super) meta: Meta,
    pub(super) name: String,
    pub(super) locks: Vec<DavLock>,
}

impl DavLivePropertyValueSnapshot for Values {
    type Metadata = Meta;

    fn metadata(&self) -> Option<&Meta> {
        Some(&self.meta)
    }

    fn display_name(&self) -> Option<&str> {
        Some(&self.name)
    }

    fn active_locks(&self) -> DavActiveLocks<'_> {
        DavActiveLocks::new(&self.locks, NOW, "")
    }
}

/// PROPFIND `allprop` over `/root/`, as a product drives it: every page of each collection, one
/// item per entry, written to a streamed multistatus; `infinity` descends into collections.
pub(super) fn propfind(tree: &Tree, infinity: bool) -> Calls {
    let file = snapshot(DavResourceState::File);
    let collection = snapshot(DavResourceState::Collection);
    let request = DavPropfindRequest::AllProp {
        include: Vec::new(),
    };
    let limits = DavPropertyMaterializationLimits::default();
    let mut writer =
        DavMultiStatusWriter::new(io::sink(), DavMultiStatusLimits::default()).expect("writer");
    let mut pending = vec![DavPath::new("/root/").expect("root")];
    while let Some(path) = pending.pop() {
        let target = run(tree.resolve(&path)).expect("resolve");
        let mut state = DavDirectoryPageState::new();
        while let Some(page) = run(read_next_directory_page(
            tree,
            &target,
            &mut state,
            256,
            DavDirectoryPageLimits {
                maximum_entries: 256,
                maximum_pages: 1_000_000,
            },
            &DavNeverCancelled,
        ))
        .expect("page")
        {
            for entry in page.entries {
                let name = String::from_utf8(entry.name().to_vec()).expect("name");
                let member = if entry.meta.collection {
                    format!("{}{name}/", path.as_str())
                } else {
                    format!("{}{name}", path.as_str())
                };
                let member_path = DavPath::new(&member).expect("member path");
                let locks = (0..tree.sink.locks_per_resource)
                    .map(|index| Sink::lock_on(&member_path, index))
                    .collect();
                let values = Values {
                    meta: entry.meta.clone(),
                    name,
                    locks,
                };
                let snapshot = if entry.meta.collection {
                    &collection
                } else {
                    &file
                };
                let item =
                    build_live_propfind_item(member.clone(), snapshot, &request, &values, limits)
                        .expect("item");
                writer.append(item).expect("append");
                if infinity && entry.meta.collection {
                    pending.push(member_path);
                }
            }
        }
    }
    writer.finish().expect("finish");
    tree.sink.counters.snapshot()
}

// --- COPY, MOVE, DELETE ----------------------------------------------------------------------

/// A mutation port that counts its steps and keeps nothing.
pub(super) struct Steps<'a>(pub(super) &'a Counters);

impl DavMutationPort for Steps<'_> {
    fn transfer_tree(
        &self,
        _transfer: DavTreeTransfer<'_>,
    ) -> impl Future<Output = Result<DavTreeTransferOutcome, DavMutationStepError>> + Send {
        std::future::ready(Ok(DavTreeTransferOutcome::Declined))
    }

    fn execute(
        &self,
        _command: DavMutationCommand,
    ) -> impl Future<Output = Result<(), DavMutationStepError>> + Send {
        bump(&self.0.steps);
        std::future::ready(Ok(()))
    }
}

pub(super) fn mutation(tree: &Tree, operation: DavMutationOperation) -> Calls {
    let destination = match operation {
        DavMutationOperation::Delete => None,
        _ => Some(DavPath::new("/copy/").expect("destination")),
    };
    let request = DavMutationRequest {
        operation,
        source: DavPath::new("/root/").expect("source"),
        source_kind: DavResourceKind::Collection,
        destination,
        destination_kind: None,
        destination_existed: false,
        overwrite: DavOverwrite::Allowed,
        depth: DavTreeDepth::Infinity,
    };
    let limits = DavMutationExecutorLimits::new(
        DavTraversalLimits {
            maximum_visited_resources: 1_000_000,
            maximum_queued_work_items: 1_000_000,
            maximum_failures: 1_000,
            maximum_depth: None,
        },
        DavDirectoryPageLimits {
            maximum_entries: 256,
            maximum_pages: 1_000_000,
        },
        256,
        1_000_000,
    );
    let outcome = run(execute_recursive_mutation(
        request,
        tree,
        &Steps(&tree.sink.counters),
        &DavNeverCancelled,
        limits,
    ));
    assert!(outcome.failures.is_empty(), "mutation failures");
    tree.sink.counters.snapshot()
}
