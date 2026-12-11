//! A namespace generated page by page, and PROPFIND and COPY/MOVE/DELETE over it.

#![expect(
    clippy::arithmetic_side_effects,
    clippy::wildcard_enum_match_arm,
    reason = "bench code: a panic fails the bench"
)]

use std::future::Future;
use std::sync::Arc;

use futures::StreamExt;

use aster_forge_webdav::discovery::capability::{DavCapabilitySnapshot, DavResourceState};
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
use aster_forge_webdav::wire::headers::Depth;
use aster_forge_webdav::wire::headers::{DavOverwrite, DavTreeDepth};
use aster_forge_webdav::wire::multistatus::{
    DavMultiStatusLimits, DavMultiStatusSourceError, multistatus_stream_response,
};
use aster_forge_webdav::wire::response::DavResponseBody;
use aster_forge_webdav::wire::xml::DavPropfindRequest;
use aster_forge_webdav::wire::xml::response::DavMultiStatusItem;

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

/// One collection being listed: its path, its target and its paging state.
struct Listing {
    path: DavPath,
    target: Target,
    state: DavDirectoryPageState<usize>,
}

/// The walk behind one streamed PROPFIND: the product's side of the source stream, which reads one
/// page at a time and builds one item per entry.
struct Walk {
    tree: Arc<Tree>,
    depth: Depth,
    file: DavCapabilitySnapshot,
    collection: DavCapabilitySnapshot,
    request: DavPropfindRequest,
    pending: Vec<DavPath>,
    listing: Option<Listing>,
    page: std::vec::IntoIter<Entry>,
}

impl Walk {
    /// The next item, reading the next page or collection when the current one is done.
    async fn next_item(&mut self) -> Option<DavMultiStatusItem> {
        loop {
            if let Some(entry) = self.page.next() {
                return Some(self.item(&entry));
            }
            if let Some(listing) = &mut self.listing {
                let page = read_next_directory_page(
                    self.tree.as_ref(),
                    &listing.target,
                    &mut listing.state,
                    256,
                    DavDirectoryPageLimits {
                        maximum_entries: 256,
                        maximum_pages: 1_000_000,
                    },
                    &DavNeverCancelled,
                )
                .await
                .expect("page");
                match page {
                    Some(page) => self.page = page.entries.into_iter(),
                    None => self.listing = None,
                }
                continue;
            }
            let path = self.pending.pop()?;
            let target = self.tree.resolve(&path).await.expect("resolve");
            self.listing = Some(Listing {
                path,
                target,
                state: DavDirectoryPageState::new(),
            });
        }
    }

    fn item(&mut self, entry: &Entry) -> DavMultiStatusItem {
        let parent = &self
            .listing
            .as_ref()
            .expect("an entry comes from a listing")
            .path;
        let name = String::from_utf8(entry.name().to_vec()).expect("name");
        let member = if entry.meta.collection {
            format!("{}{name}/", parent.as_str())
        } else {
            format!("{}{name}", parent.as_str())
        };
        let member_path = DavPath::new(&member).expect("member path");
        let locks = (0..self.tree.sink.locks_per_resource)
            .map(|index| Sink::lock_on(&member_path, index))
            .collect();
        let values = Values {
            meta: entry.meta.clone(),
            name,
            locks,
        };
        let snapshot = if entry.meta.collection {
            &self.collection
        } else {
            &self.file
        };
        let item = build_live_propfind_item(
            member,
            snapshot,
            &self.request,
            &values,
            DavPropertyMaterializationLimits::default(),
        )
        .expect("item");
        if self.depth == Depth::Infinity && entry.meta.collection {
            self.pending.push(member_path);
        }
        item
    }
}

/// PROPFIND `allprop` over `/root/`, as a product serves it: a source stream that reads each
/// collection page by page and builds one item per entry, handed to
/// `multistatus_stream_response`, whose body is drained as a transport sends it.
/// `Depth::Infinity`
/// descends into collections. Returns the port calls and the bytes of the 207 body.
pub(super) fn propfind(tree: Tree, depth: Depth) -> (Calls, u64) {
    let tree = Arc::new(tree);
    let walk = Walk {
        tree: Arc::clone(&tree),
        depth,
        file: snapshot(DavResourceState::File),
        collection: snapshot(DavResourceState::Collection),
        request: DavPropfindRequest::AllProp {
            include: Vec::new(),
        },
        pending: vec![DavPath::new("/root/").expect("root")],
        listing: None,
        page: Vec::new().into_iter(),
    };
    let source = futures::stream::unfold(walk, |mut walk| async move {
        let item = walk.next_item().await?;
        Some((Ok::<_, DavMultiStatusSourceError>(item), walk))
    });
    let response =
        multistatus_stream_response(source, DavMultiStatusLimits::default()).expect("207 response");
    let DavResponseBody::MultiStatus(body) = response.body else {
        panic!("a PROPFIND answers a streamed 207");
    };
    let sent = run(body.fold(0_u64, |sum, chunk| async move {
        sum + chunk.expect("chunk").len() as u64
    }));
    (tree.sink.counters.snapshot(), sent)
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
        destination_before: aster_forge_utils::http_validators::Existence::Missing,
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
    // Every resource is one step (the root included); a MOVE then deletes each source
    // collection. A DELETE lists each collection once, a COPY or MOVE also its destination.
    let collections = tree.collections + 1;
    let resources = collections + tree.files + tree.collections * tree.files;
    let (steps, pages) = match operation {
        DavMutationOperation::Delete => (resources, collections),
        DavMutationOperation::Copy => (resources, 2 * collections),
        DavMutationOperation::Move => (resources + collections, 2 * collections),
    };
    let calls = tree.sink.counters.snapshot();
    assert_eq!(
        (calls.steps, calls.pages),
        (steps, pages),
        "{operation:?}: the whole tree"
    );
    calls
}
