//! A request resolves each resource once (#533): the read ports take the backend's resolved
//! target, and the engine never resolves the request's own target again.
//!
//! The backend below counts every resolution, the way a database backend would count the
//! statements of a path walk, and stamps each target with the number of the resolution that made
//! it. The lock reads then show which resolution they were given.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::marker::PhantomData;
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use aster_forge_webdav::{
    methods::lock::{enforce_unlocked, member_locks, refresh_lock, unlock},
    methods::resource::{enforce_parent_collection, resolve_parent},
    methods::traversal::{
        DavDirectoryPageLimits, DavDirectoryPageState, DavNeverCancelled, read_next_directory_page,
    },
    path::DavPath,
    ports::backend::{
        DavBackendError, DavDirectoryEntry, DavDirectoryEnumerator, DavDirectoryPage,
        DavDirectoryPageRequest, DavFileSystem, DavLock, DavLockAcquireRequest,
        DavLockAcquireResult, DavLockError, DavLockRemoval, DavLockRenewal, DavLockScope,
        DavLockSystem, DavMetaData, DavTarget, DavWriteError, FsError, FsFuture, LsFuture,
    },
    ports::credential::{
        DavMutationCredentials, DavPrincipal, DavPrincipalId, resolve_mutation_credentials,
    },
    wire::headers::{DavOverwrite, DavTreeDepth, enforce_if_header_with_backends, parse_if_header},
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
    fn len(&self) -> u64 {
        0
    }

    fn modified(&self) -> Result<SystemTime, FsError> {
        Ok(NOW)
    }

    fn is_dir(&self) -> bool {
        self.is_dir
    }

    fn etag(&self) -> Option<String> {
        (!self.is_dir).then(|| "v1".to_owned())
    }

    fn created(&self) -> Result<SystemTime, FsError> {
        Ok(NOW)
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

impl DavFileSystem for Namespace {
    type Target = Counted;

    fn resolve<'a>(&'a self, path: &'a DavPath) -> FsFuture<'a, Counted> {
        let mut resolved = self.resolved.lock().unwrap();
        resolved.push(path.as_str().to_owned());
        let target = Counted {
            path: path.clone(),
            resolution: resolved.len() - 1,
        };
        Box::pin(async move { Ok(target) })
    }

    fn metadata<'a>(&'a self, target: &'a Counted) -> FsFuture<'a, Box<dyn DavMetaData>> {
        self.metadata_reads.lock().unwrap().push(target.resolution);
        let path = target.path.as_str();
        let found = if self.collections.contains(path) {
            Ok(Box::new(Meta { is_dir: true }) as Box<dyn DavMetaData>)
        } else if self.files.contains(path) {
            Ok(Box::new(Meta { is_dir: false }) as Box<dyn DavMetaData>)
        } else {
            Err(FsError::NotFound)
        };
        Box::pin(async move { found })
    }

    fn create_dir<'a>(
        &'a self,
        _path: &'a DavPath,
        _credentials: DavMutationCredentials,
    ) -> LsFuture<'a, Result<(), DavWriteError>> {
        Box::pin(async { Ok(()) })
    }
}

/// A listing of a resolved collection: each page starts from the target, never from a path.
impl DavDirectoryEnumerator for Namespace {
    type Collection = Counted;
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

    fn lock<'a>(
        &'a self,
        _request: DavLockAcquireRequest<'a>,
    ) -> LsFuture<'a, Result<DavLockAcquireResult, DavLockError>> {
        Box::pin(async { Err(DavLockError::Backend) })
    }

    fn unlock<'a>(
        &'a self,
        removal: DavLockRemoval<'a, T>,
    ) -> LsFuture<'a, Result<(), DavLockError>> {
        self.record(removal.target(), LockRead::Remove);
        Box::pin(async { Ok(()) })
    }

    fn refresh<'a>(
        &'a self,
        renewal: DavLockRenewal<'a, T>,
        _timeout: Option<Duration>,
    ) -> LsFuture<'a, Result<DavLock, DavLockError>> {
        self.record(renewal.target(), LockRead::Renew);
        let lock = self
            .held
            .iter()
            .find(|lock| lock.token == renewal.token())
            .cloned()
            .ok_or(DavLockError::TokenMismatch);
        Box::pin(async move { lock })
    }

    fn discover<'a>(
        &'a self,
        target: &'a T,
    ) -> LsFuture<'a, Result<Vec<DavLock>, DavBackendError>> {
        let locks = self.record(target, LockRead::Discover);
        Box::pin(async move { Ok(locks) })
    }

    fn discover_members<'a>(
        &'a self,
        collection: &'a T,
    ) -> LsFuture<'a, Result<Vec<DavLock>, DavBackendError>> {
        let locks = self.record(collection, LockRead::Members);
        Box::pin(async move { Ok(locks) })
    }

    fn conflicting_locks<'a>(
        &'a self,
        target: &'a T,
        depth: DavTreeDepth,
    ) -> LsFuture<'a, Result<Vec<DavLock>, DavBackendError>> {
        let locks = self.record(target, |id| LockRead::Conflicts(id, depth));
        Box::pin(async move { Ok(locks) })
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
        path: Box::new(path(root)),
        creator: Some(DavPrincipalId::new("alice").expect("principal id")),
        owner: None,
        timeout_at: None,
        timeout: None,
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
    DavRequestHead {
        method,
        target: path(target),
        origin: DavRequestOrigin {
            scheme: "https".to_owned(),
            host: "dav.example".to_owned(),
        },
        depth: None,
        overwrite: DavOverwrite::Allowed,
        destination: None,
        if_header,
    }
}

/// Evaluates the request's `If` header against `target`, the request's own resolved target.
fn evaluate_if(
    files: &Namespace,
    locks: &Locks<Counted>,
    request: &DavRequestHead,
    target: &Counted,
) -> bool {
    block_on(enforce_if_header_with_backends(
        request.if_header.as_ref(),
        files,
        locks,
        target,
        PREFIX,
        &request.origin.scheme,
        &request.origin.host,
    ))
    .is_ok()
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
        let target = block_on(files.resolve(&request.target)).expect("the request's resolution");

        assert!(
            evaluate_if(&files, &locks, &request, &target),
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
    let target = block_on(files.resolve(&request.target)).expect("the request's resolution");

    assert!(evaluate_if(&files, &locks, &request, &target));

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

    block_on(async {
        // What the product does once per request.
        let source = files.resolve(&request.target).await.expect("source");
        let destination = files
            .resolve(&path("/to/doc.txt"))
            .await
            .expect("destination");
        let source_parent = resolve_parent(&files, &source)
            .await
            .expect("source parent")
            .expect("below the mount root");
        let destination_parent = resolve_parent(&files, &destination)
            .await
            .expect("destination parent");

        enforce_parent_collection(&files, destination_parent.as_ref())
            .await
            .expect("the destination's parent is a collection");
        let credentials =
            resolve_mutation_credentials(&request, alice(), &files, &locks, &source, PREFIX)
                .await
                .expect("If is true");
        // A MOVE changes its source, its destination and both parents; the transfer checks the
        // members.
        for target in [&source, &source_parent, &destination] {
            enforce_unlocked(&locks, target, DavTreeDepth::Zero, &credentials)
                .await
                .expect("alice's token unlocks the source side");
        }
        let destination_parent = destination_parent.expect("below the mount root");
        enforce_unlocked(
            &locks,
            &destination_parent,
            DavTreeDepth::Zero,
            &credentials,
        )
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

/// UNLOCK and a LOCK refresh find the lock through the request's target and hand the same target
/// to the backend.
#[test]
fn unlock_and_refresh_read_the_request_target() {
    let files = Namespace::new(&["/locked/"], &[]);
    let locks = counted_locks(vec![alices_lock("/locked/")]);
    let target = block_on(files.resolve(&path("/locked/"))).expect("the request's resolution");
    let credentials = DavMutationCredentials::without_tokens(alice());

    block_on(unlock(&locks, &target, TOKEN, &credentials)).expect("alice removes her lock");
    let refreshing = request(DavMethod::Lock, "/locked/", Some(&format!("(<{TOKEN}>)")));
    let credentials = block_on(resolve_mutation_credentials(
        &refreshing,
        alice(),
        &files,
        &locks,
        &target,
        PREFIX,
    ))
    .expect("If is true");
    block_on(refresh_lock(&locks, &target, TOKEN, None, &credentials))
        .expect("alice refreshes her lock");

    assert_eq!(files.resolved(), ["/locked/"]);
    let reads = [
        // UNLOCK finds the lock, then removes it.
        LockRead::Discover(0),
        LockRead::Remove(0),
        // The refresh's `If` header, then the refresh.
        LockRead::Discover(0),
        LockRead::Discover(0),
        LockRead::Renew(0),
    ];
    assert_eq!(
        locks.reads(),
        reads.map(|read| ("/locked/".to_owned(), read))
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
    let target = block_on(files.resolve(&request.target)).expect("the request's resolution");
    assert!(evaluate_if(&files, &locks, &request, &target));
    let listed = block_on(async {
        files
            .metadata(&target)
            .await
            .expect("the collection exists");
        member_locks(&locks, &target).await.expect("member locks");
        let limits = DavDirectoryPageLimits::new(50, 10).expect("limits");
        let mut state = DavDirectoryPageState::new();
        let mut listed = 0;
        while let Some(page) =
            read_next_directory_page(&files, &target, &mut state, 50, limits, &DavNeverCancelled)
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
