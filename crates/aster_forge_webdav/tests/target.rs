//! A request resolves each resource once (#533): the read ports take the backend's resolved
//! target, and the engine never resolves the request's own target again.
//!
//! The backend below counts every resolution, the way a database backend would count the
//! statements of a path walk, and stamps each target with the number of the resolution that made
//! it. The lock reads then show which resolution they were given.

#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use aster_forge_utils::http_validators::Existence;
use aster_forge_webdav::ports::backend::DavEntityTag;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::marker::PhantomData;
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use aster_forge_webdav::{
    methods::lock::{enforce_parent_unlocked, enforce_unlocked, lock, member_locks, unlock},
    methods::resource::{DavParentCollectionError, enforce_parent_collection, resolve_parent},
    methods::traversal::{
        DavDirectoryPageLimits, DavDirectoryPageState, DavNeverCancelled, read_next_directory_page,
    },
    path::DavPath,
    ports::backend::{
        DavBackendError, DavBackendErrorKind, DavDirectoryEntry, DavDirectoryEnumerator,
        DavDirectoryPage, DavDirectoryPageRequest, DavFileSystem, DavLock, DavLockAcquireRequest,
        DavLockAcquireResult, DavLockError, DavLockRemoval, DavLockRenewal, DavLockScope,
        DavLockSystem, DavMetaData, DavRequestResource, DavResolve, DavResolveError, DavTarget,
        DavWriteError,
    },
    ports::credential::{
        DavMutationCredentials, DavPrincipal, DavPrincipalId, resolve_mutation_credentials,
    },
    wire::headers::{
        DavIfEvaluationError, DavProtocolErrorKind, DavTreeDepth, enforce_if_header_with_backends,
        parse_if_header,
    },
    wire::request::{DavMethod, DavRequestHead, DavRequestOrigin},
};
use futures::executor::block_on;
use http::{HeaderMap, HeaderValue};

const PREFIX: &str = "/webdav";
const TOKEN: &str = "urn:uuid:alice-lock";
const NOW: SystemTime = SystemTime::UNIX_EPOCH;

/// A resolved resource, stamped with the number of the resolution that made it.
struct Counted {
    path: DavPath,
    resolution: usize,
    /// Whether the walk found it; metadata reads the walk's answer, not the path.
    mapped: bool,
}

impl DavTarget for Counted {
    fn path(&self) -> &DavPath {
        &self.path
    }
}

struct Meta {
    is_dir: bool,
}

impl DavMetaData for Meta {
    fn content_length(&self) -> u64 {
        0
    }

    fn modified(&self) -> Option<SystemTime> {
        Some(NOW)
    }

    fn is_dir(&self) -> bool {
        self.is_dir
    }

    fn etag(&self) -> Option<DavEntityTag> {
        (!self.is_dir).then(|| DavEntityTag::new("v1").expect("entity tag"))
    }
}

struct Member {
    name: Vec<u8>,
    meta: Meta,
}

impl DavDirectoryEntry for Member {
    type Metadata = Meta;

    fn name(&self) -> &[u8] {
        &self.name
    }

    fn metadata(&self) -> &Meta {
        &self.meta
    }
}

/// A namespace of collections and files that counts its resolutions and the reads of each target.
#[derive(Default)]
struct Namespace {
    collections: HashSet<String>,
    files: HashSet<String>,
    /// Members of a collection, by its path.
    members: HashMap<String, usize>,
    /// Every resolved path, in order; a target's `resolution` indexes it.
    resolved: Mutex<Vec<String>>,
    /// The resolutions whose targets `metadata` read.
    metadata_reads: Mutex<Vec<usize>>,
    /// The resolutions whose collections were listed, one per page.
    page_reads: Mutex<Vec<usize>>,
}

impl Namespace {
    fn new(collections: &[&str], files: &[&str]) -> Self {
        Self {
            collections: collections.iter().map(|path| (*path).to_owned()).collect(),
            files: files.iter().map(|path| (*path).to_owned()).collect(),
            ..Self::default()
        }
    }

    fn resolved(&self) -> Vec<String> {
        self.resolved.lock().unwrap().clone()
    }
}

impl DavResolve for Namespace {
    type Target = Counted;

    fn resolve(
        &self,
        path: &DavPath,
    ) -> impl Future<Output = Result<Counted, DavResolveError>> + Send {
        std::future::ready({
            // Walks from the root as an id-keyed backend does, and stops at the first missing
            // collection with an unmapped target.
            let mut ancestors = Vec::new();
            let mut ancestor = path.parent();
            while let Some(collection) = ancestor {
                ancestor = collection.parent();
                ancestors.push(collection);
            }
            let mapped = ancestors.iter().rev().all(|collection| {
                *collection == DavPath::root() || self.collections.contains(collection.as_str())
            }) && (*path == DavPath::root()
                || self.collections.contains(path.as_str())
                || self.files.contains(path.as_str()));
            let mut resolved = self.resolved.lock().unwrap();
            resolved.push(path.as_str().to_owned());
            let target = Counted {
                path: path.clone(),
                resolution: resolved.len() - 1,
                mapped,
            };
            Ok(target)
        })
    }
}

impl DavFileSystem for Namespace {
    type Metadata = Meta;

    fn metadata(
        &self,
        target: &Counted,
    ) -> impl Future<Output = Result<Meta, DavBackendError>> + Send {
        std::future::ready({
            self.metadata_reads.lock().unwrap().push(target.resolution);
            let path = target.path.as_str();
            if !target.mapped {
                Err(DavBackendError::new(DavBackendErrorKind::NotFound))
            } else if self.collections.contains(path) {
                Ok(Meta { is_dir: true })
            } else if self.files.contains(path) {
                Ok(Meta { is_dir: false })
            } else {
                Err(DavBackendError::new(DavBackendErrorKind::NotFound))
            }
        })
    }

    fn create_dir(
        &self,
        _target: &Counted,
        _credentials: DavMutationCredentials,
    ) -> impl Future<Output = Result<(), DavWriteError>> + Send {
        std::future::ready(Ok(()))
    }
}

/// A listing of a resolved collection: each page starts from the target, never from a path.
impl DavDirectoryEnumerator for Namespace {
    type Cursor = usize;
    type Entry = Member;

    fn read_directory_page<'a>(
        &'a self,
        request: DavDirectoryPageRequest<'a, Counted, usize>,
    ) -> impl Future<Output = Result<DavDirectoryPage<Member, usize>, DavBackendError>> + Send + 'a
    {
        self.page_reads
            .lock()
            .unwrap()
            .push(request.collection.resolution);
        let total = self
            .members
            .get(request.collection.path.as_str())
            .copied()
            .unwrap_or(0);
        let start = request.cursor.copied().unwrap_or(0);
        let end = total.min(start + request.maximum_entries);
        let entries = (start..end)
            .map(|index| Member {
                name: format!("member-{index:04}").into_bytes(),
                meta: Meta { is_dir: false },
            })
            .collect();
        let next_cursor = (end < total).then_some(end);
        std::future::ready(Ok(DavDirectoryPage {
            entries,
            next_cursor,
        }))
    }
}

/// Which lock call saw which target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LockRead {
    Discover(usize),
    Members(usize),
    Conflicts(usize, DavTreeDepth),
    Remove(usize),
    Renew(usize),
    Acquire(usize),
}

/// Lock reads of a lock system that needs nothing from a target but its path, so it works with
/// any backend's target.
struct Locks<T> {
    held: Vec<DavLock>,
    reads: Mutex<Vec<(String, LockRead)>>,
    stamp: fn(&T) -> usize,
    target: PhantomData<fn(&T)>,
}

impl<T: DavTarget> Locks<T> {
    fn new(held: Vec<DavLock>, stamp: fn(&T) -> usize) -> Self {
        Self {
            held,
            reads: Mutex::new(Vec::new()),
            stamp,
            target: PhantomData,
        }
    }

    fn record(&self, target: &T, read: impl FnOnce(usize) -> LockRead) -> Vec<DavLock> {
        self.reads.lock().unwrap().push((
            target.path().as_str().to_owned(),
            read((self.stamp)(target)),
        ));
        self.held
            .iter()
            .filter(|lock| lock.covers(target.path()))
            .cloned()
            .collect()
    }

    fn reads(&self) -> Vec<(String, LockRead)> {
        self.reads.lock().unwrap().clone()
    }
}

impl<T: DavTarget> DavLockSystem for Locks<T> {
    type Target = T;

    fn now(&self) -> Result<SystemTime, DavBackendError> {
        Ok(NOW)
    }

    fn lock(
        &self,
        request: DavLockAcquireRequest<'_, T>,
    ) -> impl Future<Output = Result<DavLockAcquireResult, DavLockError>> + Send {
        std::future::ready({
            self.record(request.target(), LockRead::Acquire);
            // The fake counts reads and doesn't model existence; no assertion here reads this.
            Ok(DavLockAcquireResult {
                lock: DavLock {
                    token: TOKEN.to_owned(),
                    path: request.target().path().clone(),
                    creator: Some(request.creator().clone()),
                    owner: None,
                    timeout_at: None,
                    scope: request.scope(),
                    depth: request.depth(),
                },
                resource_before: Existence::Exists,
            })
        })
    }

    fn unlock(
        &self,
        removal: DavLockRemoval<'_, T>,
    ) -> impl Future<Output = Result<(), DavLockError>> + Send {
        std::future::ready({
            self.record(removal.target(), LockRead::Remove);
            Ok(())
        })
    }

    fn refresh(
        &self,
        renewal: DavLockRenewal<'_, T>,
    ) -> impl Future<Output = Result<DavLock, DavLockError>> + Send {
        std::future::ready({
            self.record(renewal.target(), LockRead::Renew);
            self.held
                .iter()
                .find(|lock| lock.token == renewal.token())
                .cloned()
                .ok_or(DavLockError::TokenMismatch)
        })
    }

    fn discover(
        &self,
        target: &T,
    ) -> impl Future<Output = Result<Vec<DavLock>, DavBackendError>> + Send {
        std::future::ready(Ok(self.record(target, LockRead::Discover)))
    }

    fn discover_members(
        &self,
        collection: &T,
    ) -> impl Future<Output = Result<Vec<DavLock>, DavBackendError>> + Send {
        std::future::ready(Ok(self.record(collection, LockRead::Members)))
    }

    fn conflicting_locks(
        &self,
        target: &T,
        depth: DavTreeDepth,
    ) -> impl Future<Output = Result<Vec<DavLock>, DavBackendError>> + Send {
        std::future::ready(Ok(self.record(target, |id| LockRead::Conflicts(id, depth))))
    }
}

fn counted_locks(held: Vec<DavLock>) -> Locks<Counted> {
    Locks::new(held, |target| target.resolution)
}

fn path(value: &str) -> DavPath {
    DavPath::new(value).expect("test path")
}

fn alice() -> DavPrincipal {
    DavPrincipal::Authenticated(DavPrincipalId::new("alice").expect("principal id"))
}

fn alices_lock(root: &str) -> DavLock {
    DavLock {
        token: TOKEN.to_owned(),
        path: path(root),
        creator: Some(DavPrincipalId::new("alice").expect("principal id")),
        owner: None,
        timeout_at: None,
        scope: DavLockScope::Exclusive,
        depth: DavTreeDepth::Infinity,
    }
}

fn request(method: DavMethod, target: &str, if_header: Option<&str>) -> DavRequestHead {
    let if_header = if_header.and_then(|value| {
        let mut headers = HeaderMap::new();
        headers.insert("If", HeaderValue::from_str(value).expect("If value"));
        parse_if_header(&headers).expect("If grammar")
    });
    let origin = "https://dav.example"
        .parse::<DavRequestOrigin>()
        .expect("origin");
    let uri: http::Uri = format!("{PREFIX}{target}").parse().expect("request URI");
    let target = DavRequestHead::parse_target(&uri, PREFIX, &origin).expect("request target");
    let mut head = DavRequestHead::parse_known_method(
        DavMethod::Get,
        &target,
        &HeaderMap::new(),
        aster_forge_webdav::wire::headers::DavPropfindDepthPolicy::AllowInfinity,
    )
    .expect("request head");
    head.method = method;
    head.if_header = if_header;
    head
}

/// Resolves the request's own resource, once, as the product does at the start of a request.
fn resolve_request<'h>(
    files: &Namespace,
    request: &'h DavRequestHead,
) -> DavRequestResource<'h, Counted> {
    let target = block_on(files.resolve(request.target())).expect("the request's resolution");
    DavRequestResource::bind(request, target).expect("the request's own path")
}

/// Evaluates the request's `If` header against its own resource.
fn evaluate_if(
    files: &Namespace,
    locks: &Locks<Counted>,
    resource: &DavRequestResource<'_, Counted>,
) -> Result<(), DavIfEvaluationError> {
    block_on(enforce_if_header_with_backends(
        files, locks, resource, PREFIX,
    ))
}

/// Untagged lists, and lists tagged with the request's own URL, read the request's target: the
/// engine resolves nothing, and reads the target's state once for all of them.
#[test]
fn the_if_header_reads_the_request_target_without_resolving_it() {
    for if_header in [
        r#"(["wrong"]) (<urn:uuid:alice-lock> ["v1"])"#,
        r#"</webdav/doc.txt> (["wrong"]) </webdav/doc.txt> (<urn:uuid:alice-lock> ["v1"])"#,
    ] {
        let files = Namespace::new(&[], &["/doc.txt"]);
        let locks = counted_locks(vec![alices_lock("/doc.txt")]);
        let request = request(DavMethod::Get, "/doc.txt", Some(if_header));
        let resource = resolve_request(&files, &request);

        assert_eq!(
            evaluate_if(&files, &locks, &resource),
            Ok(()),
            "{if_header}"
        );

        assert_eq!(files.resolved(), ["/doc.txt"], "{if_header}");
        assert_eq!(*files.metadata_reads.lock().unwrap(), [0], "{if_header}");
        assert_eq!(
            locks.reads(),
            [("/doc.txt".to_owned(), LockRead::Discover(0))],
            "{if_header}"
        );
    }
}

/// A collection named with and without its trailing slash is one resource: a tag that spells the
/// request's own collection the other way resolves nothing either.
#[test]
fn the_if_header_matches_the_request_collection_in_either_spelling() {
    for (requested, tagged) in [
        ("/folder/", "/webdav/folder"),
        ("/folder", "/webdav/folder/"),
    ] {
        let files = Namespace::new(&["/folder/", "/folder"], &[]);
        let locks = counted_locks(vec![alices_lock("/folder/")]);
        let if_header = format!("<{tagged}> (<{TOKEN}>)");
        let request = request(DavMethod::Put, requested, Some(&if_header));
        let resource = resolve_request(&files, &request);

        assert_eq!(evaluate_if(&files, &locks, &resource), Ok(()), "{tagged}");
        assert_eq!(files.resolved(), [requested], "{tagged}");
    }
}

/// A path below a missing collection resolves to an unmapped target, as the contract of
/// `resolve` asks of an id-keyed backend. The protocol's answers are then the engine's: a tag on it
/// has no state (412 for a condition that needs one), and a missing parent is a conflict (409).
#[test]
fn a_path_below_a_missing_collection_is_unmapped_and_its_parent_conflicts() {
    let files = Namespace::new(&[], &["/doc.txt"]);
    let locks = counted_locks(Vec::new());
    let request_with = |if_header: &str| request(DavMethod::Put, "/doc.txt", Some(if_header));

    let needs_state = request_with(r#"</webdav/missing/new.txt> (["v1"])"#);
    let resource = resolve_request(&files, &needs_state);
    assert!(matches!(
        evaluate_if(&files, &locks, &resource),
        Err(DavIfEvaluationError::Protocol(error))
            if error.kind() == DavProtocolErrorKind::PreconditionFailed
    ));
    let negated = request_with(r#"</webdav/missing/new.txt> (Not ["v1"])"#);
    let resource = resolve_request(&files, &negated);
    assert_eq!(evaluate_if(&files, &locks, &resource), Ok(()));

    let put = request(DavMethod::Put, "/missing/new.txt", None);
    let target = resolve_request(&files, &put);
    assert!(!target.target().mapped);
    let parent = block_on(resolve_parent(&files, target.target())).expect("parent resolves");
    assert_eq!(
        block_on(enforce_parent_collection(&files, &parent)),
        Err(DavParentCollectionError::Conflict)
    );
}

/// Every other resource the header names is resolved once and read once, however many lists
/// name it.
#[test]
fn the_if_header_resolves_each_other_resource_once() {
    let files = Namespace::new(&["/folder/"], &["/doc.txt", "/other.txt"]);
    let locks = counted_locks(Vec::new());
    let request = request(
        DavMethod::Put,
        "/doc.txt",
        Some(
            r#"</webdav/other.txt> (["no"]) </webdav/folder/> (["no"]) </webdav/other.txt> (["still-no"]) </webdav/folder/> (Not ["no"])"#,
        ),
    );
    let resource = resolve_request(&files, &request);

    assert_eq!(evaluate_if(&files, &locks, &resource), Ok(()));

    assert_eq!(files.resolved(), ["/doc.txt", "/other.txt", "/folder/"]);
    assert_eq!(*files.metadata_reads.lock().unwrap(), [1, 2]);
    assert_eq!(
        locks.reads(),
        [
            ("/other.txt".to_owned(), LockRead::Discover(1)),
            ("/folder/".to_owned(), LockRead::Discover(2)),
        ]
    );
}

/// A MOVE resolves its source, its destination and their parents once each. The `If` header, the
/// parent check and the four lock checks read those targets and resolve nothing themselves.
#[test]
fn a_move_preflight_resolves_each_of_its_four_resources_once() {
    let files = Namespace::new(&["/from/", "/to/"], &["/from/doc.txt"]);
    let locks = counted_locks(vec![alices_lock("/from/")]);
    let request = request(
        DavMethod::Move,
        "/from/doc.txt",
        Some(&format!("(<{TOKEN}>)")),
    );

    // What the product does once per request.
    let source = resolve_request(&files, &request);
    block_on(async {
        let destination = files
            .resolve(&path("/to/doc.txt"))
            .await
            .expect("destination");
        let source_parent = resolve_parent(&files, source.target())
            .await
            .expect("source parent");
        let destination_parent = resolve_parent(&files, &destination)
            .await
            .expect("destination parent");

        enforce_parent_collection(&files, &destination_parent)
            .await
            .expect("the destination's parent is a collection");
        let credentials = resolve_mutation_credentials(alice(), &files, &locks, &source, PREFIX)
            .await
            .expect("If is true");
        // A MOVE changes its source, its destination and both parents; the transfer checks the
        // members.
        enforce_unlocked(&locks, source.target(), DavTreeDepth::Zero, &credentials)
            .await
            .expect("alice's token unlocks the source");
        enforce_parent_unlocked(&locks, &source_parent, &credentials)
            .await
            .expect("alice's token unlocks the source's parent");
        enforce_unlocked(&locks, &destination, DavTreeDepth::Zero, &credentials)
            .await
            .expect("nothing locks the destination");
        enforce_parent_unlocked(&locks, &destination_parent, &credentials)
            .await
            .expect("nothing locks the destination's parent");
    });

    assert_eq!(
        files.resolved(),
        ["/from/doc.txt", "/to/doc.txt", "/from/", "/to/"]
    );
    // The parent check read the destination's parent; the `If` header read the source.
    assert_eq!(*files.metadata_reads.lock().unwrap(), [3, 0]);
    assert_eq!(
        locks.reads(),
        [
            ("/from/doc.txt".to_owned(), LockRead::Discover(0)),
            (
                "/from/doc.txt".to_owned(),
                LockRead::Conflicts(0, DavTreeDepth::Zero)
            ),
            (
                "/from/".to_owned(),
                LockRead::Conflicts(2, DavTreeDepth::Zero)
            ),
            (
                "/to/doc.txt".to_owned(),
                LockRead::Conflicts(1, DavTreeDepth::Zero)
            ),
            (
                "/to/".to_owned(),
                LockRead::Conflicts(3, DavTreeDepth::Zero)
            ),
        ]
    );
}

/// A request to `target` with exactly `headers`, parsed as a transport does.
fn request_with_headers(
    method: DavMethod,
    target: &str,
    headers: &[(&str, &str)],
) -> DavRequestHead {
    let origin = "https://dav.example"
        .parse::<DavRequestOrigin>()
        .expect("origin");
    let uri: http::Uri = format!("{PREFIX}{target}").parse().expect("request URI");
    let target = DavRequestHead::parse_target(&uri, PREFIX, &origin).expect("request target");
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        map.insert(
            http::header::HeaderName::from_bytes(name.as_bytes()).expect("header name"),
            HeaderValue::from_str(value).expect("header value"),
        );
    }
    DavRequestHead::parse_known_method(
        method,
        &target,
        &map,
        aster_forge_webdav::wire::headers::DavPropfindDepthPolicy::AllowInfinity,
    )
    .expect("request head")
}

const LOCKINFO: &str = r#"<D:lockinfo xmlns:D="DAV:"><D:lockscope><D:exclusive/></D:lockscope><D:locktype><D:write/></D:locktype></D:lockinfo>"#;

/// UNLOCK and a LOCK refresh find the lock through the request's target and hand the same target
/// to the backend.
#[test]
fn unlock_and_refresh_read_the_request_target() {
    let files = Namespace::new(&["/locked/"], &[]);
    let locks = counted_locks(vec![alices_lock("/locked/")]);

    let unlocking = request_with_headers(
        DavMethod::Unlock,
        "/locked/",
        &[("Lock-Token", &format!("<{TOKEN}>"))],
    );
    let resource = resolve_request(&files, &unlocking);
    let response = block_on(unlock(&files, &locks, &resource, alice(), PREFIX));
    assert_eq!(response.status, http::StatusCode::NO_CONTENT);

    let refreshing = request_with_headers(
        DavMethod::Lock,
        "/locked/",
        &[("If", &format!("(<{TOKEN}>)"))],
    );
    let resource = resolve_request(&files, &refreshing);
    let response = block_on(lock(
        &files,
        &locks,
        &resource,
        alice(),
        b"",
        Duration::from_mins(1),
        PREFIX,
    ));
    assert_eq!(response.status, http::StatusCode::OK);

    assert_eq!(files.resolved(), ["/locked/", "/locked/"]);
    let reads = [
        // UNLOCK finds the lock, then removes it.
        LockRead::Discover(0),
        LockRead::Remove(0),
        // The refresh's `If` header, then the refresh.
        LockRead::Discover(1),
        LockRead::Discover(1),
        LockRead::Renew(1),
    ];
    assert_eq!(
        locks.reads(),
        reads.map(|read| ("/locked/".to_owned(), read))
    );
}

/// A LOCK that creates a lock: the parent check and the acquisition read the request's one
/// resolution, and the backend gets that resolution to start its transaction from.
#[test]
fn a_lock_acquisition_reads_the_request_resource_once() {
    let files = Namespace::new(&["/folder/"], &[]);
    let locks = counted_locks(Vec::new());
    let request = request_with_headers(DavMethod::Lock, "/folder/new.txt", &[("Depth", "0")]);
    let resource = resolve_request(&files, &request);

    let response = block_on(lock(
        &files,
        &locks,
        &resource,
        alice(),
        LOCKINFO.as_bytes(),
        Duration::from_mins(1),
        PREFIX,
    ));

    assert_eq!(response.status, http::StatusCode::OK);
    assert_eq!(files.resolved(), ["/folder/new.txt", "/folder/"]);
    // Whether the URL is mapped decides whether the parent's locks apply.
    assert_eq!(*files.metadata_reads.lock().unwrap(), [0]);
    assert_eq!(
        locks.reads(),
        [
            (
                "/folder/".to_owned(),
                LockRead::Conflicts(1, DavTreeDepth::Zero)
            ),
            ("/folder/new.txt".to_owned(), LockRead::Acquire(0)),
        ]
    );
}

/// What a `Depth: 1` PROPFIND resolves and reads: the counts do not grow with the members.
#[derive(Debug, PartialEq, Eq)]
struct ListingCost {
    resolutions: usize,
    metadata_reads: usize,
    lock_reads: Vec<(String, LockRead)>,
    listed_entries: usize,
}

/// The listing of a `Depth: 1` PROPFIND of a collection with `members` members, after the request
/// resolved it once: its `If` header, its metadata, the locks of its members, and its pages.
fn list(members: usize) -> (ListingCost, Vec<usize>) {
    let mut files = Namespace::new(&["/list/"], &[]);
    files.members.insert("/list/".to_owned(), members);
    let locks = counted_locks(Vec::new());
    let request = request(DavMethod::Propfind, "/list/", Some("(Not <urn:uuid:none>)"));
    let resource = resolve_request(&files, &request);
    assert_eq!(evaluate_if(&files, &locks, &resource), Ok(()));
    let target = resource.target();
    let listed = block_on(async {
        files.metadata(target).await.expect("the collection exists");
        member_locks(&locks, target).await.expect("member locks");
        let limits = DavDirectoryPageLimits::new(50, 10).expect("limits");
        let mut state = DavDirectoryPageState::new();
        let mut listed = 0;
        while let Some(page) =
            read_next_directory_page(&files, target, &mut state, 50, limits, &DavNeverCancelled)
                .await
                .expect("a page")
        {
            listed += page.entries.len();
        }
        listed
    });
    let cost = ListingCost {
        resolutions: files.resolved().len(),
        metadata_reads: files.metadata_reads.lock().unwrap().len(),
        lock_reads: locks.reads(),
        listed_entries: listed,
    };
    let pages = files.page_reads.lock().unwrap().clone();
    (cost, pages)
}

#[test]
fn a_listing_resolves_its_collection_once_however_many_members_it_has() {
    let (few, few_pages) = list(3);
    let (many, many_pages) = list(120);

    let expected = |listed_entries| ListingCost {
        resolutions: 1,
        // The `If` header and the response's own metadata.
        metadata_reads: 2,
        lock_reads: vec![
            ("/list/".to_owned(), LockRead::Discover(0)),
            ("/list/".to_owned(), LockRead::Members(0)),
        ],
        listed_entries,
    };
    assert_eq!(few, expected(3));
    assert_eq!(many, expected(120));
    // Every page lists the request's own resolution.
    assert_eq!(few_pages, [0]);
    assert_eq!(many_pages, [0, 0, 0]);
}

/// The product resolves the request's path once, before the method's headers are parsed (its
/// capability snapshot needs the target), and binds that one resolution to the parsed head. A
/// target resolved from another path is refused, so no check of the request reads another
/// resource.
#[test]
fn one_resolution_before_the_head_serves_the_request() {
    let files = Namespace::new(&[], &["/doc.txt", "/other.txt"]);
    let origin = "https://dav.example"
        .parse::<DavRequestOrigin>()
        .expect("origin");
    let uri: http::Uri = format!("{PREFIX}/doc.txt").parse().expect("request URI");
    let request_target =
        DavRequestHead::parse_target(&uri, PREFIX, &origin).expect("request target");
    // Before the head: the capability gate reads this target.
    let target = block_on(files.resolve(request_target.target())).expect("resolution");
    let head = DavRequestHead::parse_known_method(
        DavMethod::Put,
        &request_target,
        &HeaderMap::new(),
        aster_forge_webdav::wire::headers::DavPropfindDepthPolicy::AllowInfinity,
    )
    .expect("request head");
    let resource = DavRequestResource::bind(&head, target).expect("the request's own target");
    let locks = counted_locks(Vec::new());
    assert_eq!(evaluate_if(&files, &locks, &resource), Ok(()));
    assert_eq!(files.resolved(), ["/doc.txt"]);

    let other = block_on(files.resolve(&path("/other.txt"))).expect("resolution");
    let Err(mismatch) = DavRequestResource::bind(&head, other) else {
        panic!("another path's target binds to no request");
    };
    assert_eq!(mismatch.request.as_str(), "/doc.txt");
    assert_eq!(mismatch.target.as_str(), "/other.txt");
}
