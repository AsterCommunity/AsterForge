//! Contract tests for recursive COPY, MOVE, and DELETE execution.
//!
//! This file holds the shared fixtures (entries, enumerator, port, limits); each submodule covers
//! one method or one rule across methods.

#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    reason = "test code: a panic fails the test"
)]

use aster_forge_utils::http_validators::Existence;
use aster_forge_webdav::ports::backend::DavEntityTag;
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::SystemTime;

use aster_forge_webdav::{
    methods::mutation::{
        DavMutationCommand, DavMutationExecutorLimits, DavMutationOperation, DavMutationPort,
        DavMutationRequest, DavMutationStepError, DavMutationStepKind, DavMutationStop,
        DavMutationTargetRole, DavTreeTransfer, DavTreeTransferOutcome, execute_recursive_mutation,
        mutation_outcome_response,
    },
    methods::traversal::{
        DavCancellationToken, DavDirectoryPageLimits, DavNeverCancelled, DavTraversalLimits,
    },
    path::DavPath,
    ports::backend::{
        DavBackendError, DavBackendErrorKind, DavDirectoryEntry, DavDirectoryEnumerator,
        DavDirectoryPage, DavDirectoryPageRequest, DavLockRefusal, DavMetaData, DavResolve,
        DavResolveError, DavResourceKind, DavTarget,
    },
    wire::headers::{DavOverwrite, DavTreeDepth},
    wire::multistatus::DavMultiStatusLimits,
    wire::response::DavResponseBody,
};
use http::StatusCode;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Meta {
    collection: bool,
}

impl DavMetaData for Meta {
    fn content_length(&self) -> u64 {
        0
    }

    fn modified(&self) -> Option<SystemTime> {
        Some(SystemTime::UNIX_EPOCH)
    }

    fn is_dir(&self) -> bool {
        self.collection
    }

    fn etag(&self) -> Option<DavEntityTag> {
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    name: Vec<u8>,
    stable_key: Vec<u8>,
    meta: Meta,
}

impl Entry {
    fn file(name: &str) -> Self {
        Self {
            name: name.as_bytes().to_vec(),
            stable_key: name.as_bytes().to_vec(),
            meta: Meta { collection: false },
        }
    }

    fn collection(name: &str) -> Self {
        Self {
            name: name.as_bytes().to_vec(),
            stable_key: name.as_bytes().to_vec(),
            meta: Meta { collection: true },
        }
    }

    fn with_stable_key(mut self, stable_key: &[u8]) -> Self {
        self.stable_key = stable_key.to_vec();
        self
    }
}

impl DavDirectoryEntry for Entry {
    type Metadata = Meta;

    fn name(&self) -> &[u8] {
        &self.name
    }

    fn metadata(&self) -> &Self::Metadata {
        &self.meta
    }

    fn stable_key(&self) -> &[u8] {
        &self.stable_key
    }
}

#[derive(Debug, Default)]
struct Enumerator {
    entries: BTreeMap<String, Vec<Entry>>,
    failures: BTreeMap<String, DavBackendErrorKind>,
    /// Every collection the walk named, in order; a [`Listed`] indexes it.
    named: Mutex<Vec<String>>,
    /// The naming each page request carried.
    pages: Mutex<Vec<usize>>,
}

/// A collection the walk named through `collection_at`, stamped with that naming.
struct Listed {
    path: DavPath,
    naming: usize,
}

impl Enumerator {
    fn with(mut self, path: &str, mut entries: Vec<Entry>) -> Self {
        entries.sort_by(|left, right| left.name.cmp(&right.name));
        self.entries.insert(path.to_owned(), entries);
        self
    }

    fn failing(self, path: &str) -> Self {
        self.refusing(path, DavBackendErrorKind::Internal)
    }

    /// Reading `path` fails with `kind`.
    fn refusing(mut self, path: &str, kind: DavBackendErrorKind) -> Self {
        self.failures.insert(path.to_owned(), kind);
        self
    }

    fn named(&self) -> Vec<String> {
        self.named.lock().unwrap().clone()
    }

    fn pages(&self) -> Vec<usize> {
        self.pages.lock().unwrap().clone()
    }
}

impl DavTarget for Listed {
    fn path(&self) -> &DavPath {
        &self.path
    }
}

/// The walk resolves each collection it lists once; `named` records the resolutions.
impl DavResolve for Enumerator {
    type Target = Listed;

    fn resolve<'a>(
        &'a self,
        path: &'a DavPath,
    ) -> impl Future<Output = Result<Listed, DavResolveError>> + Send + 'a {
        let mut named = self.named.lock().unwrap();
        named.push(path.as_str().to_owned());
        let listed = Listed {
            path: path.clone(),
            naming: named.len() - 1,
        };
        std::future::ready(Ok(listed))
    }
}

impl DavDirectoryEnumerator for Enumerator {
    type Cursor = usize;
    type Entry = Entry;

    fn read_directory_page<'a>(
        &'a self,
        request: DavDirectoryPageRequest<'a, Self::Target, Self::Cursor>,
    ) -> impl Future<Output = Result<DavDirectoryPage<Self::Entry, Self::Cursor>, DavBackendError>>
    {
        self.pages.lock().unwrap().push(request.collection.naming);
        if let Some(kind) = self.failures.get(request.collection.path.as_str()) {
            return std::future::ready(Err(DavBackendError::new(*kind)));
        }
        let entries = self
            .entries
            .get(request.collection.path.as_str())
            .cloned()
            .unwrap_or_default();
        let start = request.cursor.copied().unwrap_or(0);
        let end = start
            .saturating_add(request.maximum_entries)
            .min(entries.len());
        std::future::ready(Ok(DavDirectoryPage {
            entries: entries[start..end].to_vec(),
            next_cursor: (end < entries.len()).then_some(end),
        }))
    }
}

#[derive(Debug, Default)]
struct Port {
    commands: Mutex<Vec<DavMutationCommand>>,
    failures: BTreeMap<String, DavMutationStepError>,
    cancellation: Option<DavCancellationToken>,
    cancel_after: Option<usize>,
}

impl Port {
    fn failing(mut self, path: &str, error: DavMutationStepError) -> Self {
        self.failures.insert(path.to_owned(), error);
        self
    }

    fn cancelling(token: DavCancellationToken, cancel_after: usize) -> Self {
        Self {
            cancellation: Some(token),
            cancel_after: Some(cancel_after),
            ..Self::default()
        }
    }

    fn commands(&self) -> Vec<DavMutationCommand> {
        self.commands.lock().unwrap().clone()
    }
}

impl DavMutationPort for Port {
    fn transfer_tree(
        &self,
        _transfer: DavTreeTransfer<'_>,
    ) -> impl Future<Output = Result<DavTreeTransferOutcome, DavMutationStepError>> {
        std::future::ready(Ok(DavTreeTransferOutcome::Declined))
    }

    fn execute(
        &self,
        command: DavMutationCommand,
    ) -> impl Future<Output = Result<(), DavMutationStepError>> {
        // A failure is keyed by the step's destination, or by the resource of a deletion.
        let affected = command
            .destination
            .as_ref()
            .unwrap_or(&command.source)
            .as_str()
            .to_owned();
        let mut commands = self.commands.lock().unwrap();
        commands.push(command);
        if self.cancel_after == Some(commands.len())
            && let Some(cancellation) = &self.cancellation
        {
            cancellation.cancel();
        }
        drop(commands);
        std::future::ready(self.failures.get(&affected).cloned().map_or(Ok(()), Err))
    }
}

fn limits(
    visited: usize,
    queued: usize,
    failures: usize,
    depth: usize,
    directory_entries: usize,
) -> DavMutationExecutorLimits {
    DavMutationExecutorLimits::new(
        DavTraversalLimits::new(visited, queued, failures, Some(depth)),
        DavDirectoryPageLimits::new(2, 16).unwrap(),
        2,
        directory_entries,
    )
}

fn limits_with_pages(
    visited: usize,
    queued: usize,
    failures: usize,
    depth: usize,
    pages: usize,
    page_entries: usize,
    directory_entries: usize,
) -> DavMutationExecutorLimits {
    DavMutationExecutorLimits::new(
        DavTraversalLimits::new(visited, queued, failures, Some(depth)),
        DavDirectoryPageLimits::new(page_entries, pages).unwrap(),
        page_entries,
        directory_entries,
    )
}

fn request(operation: DavMutationOperation) -> DavMutationRequest {
    DavMutationRequest {
        operation,
        source: DavPath::new("/source/").unwrap(),
        source_kind: DavResourceKind::Collection,
        destination: (operation != DavMutationOperation::Delete)
            .then(|| DavPath::new("/destination/").unwrap()),
        destination_kind: None,
        destination_before: Existence::Missing,
        overwrite: DavOverwrite::Allowed,
        depth: DavTreeDepth::Infinity,
    }
}

#[path = "mutation/committed.rs"]
mod committed;
#[path = "mutation/copy.rs"]
mod copy;
#[path = "mutation/delete.rs"]
mod delete;
#[path = "mutation/limits.rs"]
mod limits;
#[path = "mutation/move.rs"]
mod r#move;
#[path = "mutation/replacement.rs"]
mod replacement;
#[path = "mutation/side.rs"]
mod side;
#[path = "mutation/tree.rs"]
mod tree;
