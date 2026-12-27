//! A backend that stores nothing, the capabilities it declares, and the request parts every
//! scenario builds.

#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    clippy::wildcard_enum_match_arm,
    reason = "bench code: a panic fails the bench"
)]

use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

use aster_forge_webdav::discovery::capability::{
    DavCapabilityDeclaration, DavCapabilityProvider, DavCapabilitySnapshot, DavClass1Support,
    DavClass2Profile, DavClass2Support, DavLockingCapability, DavPartialPutCapability,
    DavPartialPutSupport, DavPrivateUpdateRangeCapability, DavPrivateUpdateRangeSupport,
    DavResourceState, DavWithPartialPut, DavWithPrivateUpdateRange, DavWritePrecondition,
    plan_capabilities,
};
use aster_forge_webdav::path::DavPath;
use aster_forge_webdav::ports::backend::{
    DavBackendError, DavEntityTag, DavFileSystem, DavLock, DavLockAcquireRequest,
    DavLockAcquireResult, DavLockError, DavLockRemoval, DavLockRenewal, DavLockScope,
    DavLockSystem, DavMetaData, DavRandomWriteHandle, DavResolve, DavResolveError, DavTarget,
    DavWriteError, DavWriteHandle, DavWriteMode, DavWriteOptions, DavWriteSystem,
};
use aster_forge_webdav::ports::credential::{DavMutationCredentials, DavPrincipal, DavPrincipalId};
use aster_forge_webdav::wire::headers::DavTreeDepth;
use aster_forge_webdav::wire::request::{
    DavMethod, DavMethodSet, DavRequestHead, DavRequestOrigin,
};
use aster_forge_webdav::wire::response::{DavBodyError, DavResponse};
use bytes::Bytes;
use http::{HeaderMap, HeaderValue, Uri};

use crate::heap::WRITTEN;

// --- Port call counting ----------------------------------------------------------------------

#[derive(Debug, Default, Clone, Copy)]
pub(super) struct Calls {
    pub(super) resolve: usize,
    pub(super) metadata: usize,
    pub(super) discover: usize,
    pub(super) pages: usize,
    pub(super) steps: usize,
    /// Complete writes opened (`open_write`).
    pub(super) full_writes: usize,
    /// Range writes opened (`open_range_write`).
    pub(super) range_writes: usize,
}

#[derive(Default)]
pub(super) struct Counters {
    pub(super) resolve: AtomicUsize,
    pub(super) metadata: AtomicUsize,
    pub(super) discover: AtomicUsize,
    pub(super) pages: AtomicUsize,
    pub(super) steps: AtomicUsize,
    pub(super) full_writes: AtomicUsize,
    pub(super) range_writes: AtomicUsize,
}

impl Counters {
    pub(super) fn snapshot(&self) -> Calls {
        Calls {
            resolve: self.resolve.load(Ordering::Relaxed),
            metadata: self.metadata.load(Ordering::Relaxed),
            discover: self.discover.load(Ordering::Relaxed),
            pages: self.pages.load(Ordering::Relaxed),
            steps: self.steps.load(Ordering::Relaxed),
            full_writes: self.full_writes.load(Ordering::Relaxed),
            range_writes: self.range_writes.load(Ordering::Relaxed),
        }
    }
}

pub(super) fn bump(counter: &AtomicUsize) {
    counter.fetch_add(1, Ordering::Relaxed);
}

// --- A backend that stores nothing -----------------------------------------------------------

pub(super) const NOW: SystemTime = SystemTime::UNIX_EPOCH;

/// A resolved resource: its path.
pub(super) struct Target(pub(super) DavPath);

impl DavTarget for Target {
    fn path(&self) -> &DavPath {
        &self.0
    }
}

#[derive(Debug, Clone)]
pub(super) struct Meta {
    pub(super) collection: bool,
    pub(super) length: u64,
}

impl DavMetaData for Meta {
    fn content_length(&self) -> u64 {
        self.length
    }

    fn modified(&self) -> Option<SystemTime> {
        Some(NOW)
    }

    fn is_dir(&self) -> bool {
        self.collection
    }

    fn etag(&self) -> Option<DavEntityTag> {
        DavEntityTag::new("v1").ok()
    }

    fn content_type(&self) -> Option<&str> {
        (!self.collection).then_some("application/octet-stream")
    }
}

/// `/file` is a file of `file_length` bytes; every path ending in `/` but `/new/` is a
/// collection; every other path is unmapped. Writes count their bytes and keep none.
pub(super) struct Sink {
    pub(super) file_length: u64,
    pub(super) locks_per_resource: usize,
    pub(super) counters: Counters,
}

impl Sink {
    pub(super) fn new(file_length: u64) -> Self {
        Self {
            file_length,
            locks_per_resource: 0,
            counters: Counters::default(),
        }
    }

    pub(super) fn lock_on(path: &DavPath, index: usize) -> DavLock {
        DavLock {
            token: format!("urn:uuid:00000000-0000-0000-0000-{index:012}"),
            path: path.clone(),
            creator: DavPrincipalId::new("alice"),
            owner: None,
            timeout_at: Some(NOW + Duration::from_hours(1)),
            scope: DavLockScope::Shared,
            depth: DavTreeDepth::Zero,
        }
    }
}

impl DavResolve for Sink {
    type Target = Target;

    fn resolve<'a>(
        &'a self,
        path: &'a DavPath,
    ) -> impl Future<Output = Result<Target, DavResolveError>> + Send + 'a {
        bump(&self.counters.resolve);
        std::future::ready(Ok(Target(path.clone())))
    }
}

impl DavFileSystem for Sink {
    type Metadata = Meta;

    fn metadata<'a>(
        &'a self,
        target: &'a Target,
    ) -> impl Future<Output = Result<Meta, DavBackendError>> + Send + 'a {
        bump(&self.counters.metadata);
        let path = target.0.as_str();
        std::future::ready(if path.ends_with('/') && path != "/new/" {
            Ok(Meta {
                collection: true,
                length: 0,
            })
        } else if path == "/file" {
            Ok(Meta {
                collection: false,
                length: self.file_length,
            })
        } else {
            Err(DavBackendError::new(
                aster_forge_webdav::ports::backend::DavBackendErrorKind::NotFound,
            ))
        })
    }

    fn create_dir<'a>(
        &'a self,
        _target: &'a Target,
        _credentials: DavMutationCredentials,
    ) -> impl Future<Output = Result<(), DavWriteError>> + Send + 'a {
        std::future::ready(Ok(()))
    }
}

/// A write that counts its bytes.
pub(super) struct CountingWrite {
    pub(super) written: u64,
    pub(super) length: u64,
}

impl DavWriteHandle for CountingWrite {
    fn write_bytes(
        &mut self,
        buf: Bytes,
    ) -> impl Future<Output = Result<(), DavBackendError>> + Send + '_ {
        self.written += buf.len() as u64;
        WRITTEN.fetch_add(buf.len() as u64, Ordering::Relaxed);
        std::future::ready(Ok(()))
    }

    fn finish(self) -> impl Future<Output = Result<(), DavWriteError>> + Send {
        std::future::ready(Ok(()))
    }

    fn abort(self) -> impl Future<Output = Result<(), DavBackendError>> + Send {
        std::future::ready(Ok(()))
    }
}

impl DavRandomWriteHandle for CountingWrite {
    fn current_length(&self) -> u64 {
        self.length
    }

    fn write_at(
        &mut self,
        offset: u64,
        buf: Bytes,
    ) -> impl Future<Output = Result<(), DavBackendError>> + Send + '_ {
        self.written += buf.len() as u64;
        WRITTEN.fetch_add(buf.len() as u64, Ordering::Relaxed);
        self.length = self.length.max(offset + buf.len() as u64);
        std::future::ready(Ok(()))
    }

    fn finish(self) -> impl Future<Output = Result<(), DavWriteError>> + Send {
        std::future::ready(Ok(()))
    }

    fn abort(self) -> impl Future<Output = Result<(), DavBackendError>> + Send {
        std::future::ready(Ok(()))
    }
}

impl DavWriteSystem for Sink {
    type Handle = CountingWrite;
    type RangeHandle = CountingWrite;
    type Version = Meta;

    fn version<'a>(&'a self, metadata: &'a Meta) -> Option<&'a Meta> {
        Some(metadata)
    }

    fn open_write<'a>(
        &'a self,
        _target: &'a Target,
        _mode: DavWriteMode<'a, Meta>,
        _options: DavWriteOptions,
    ) -> impl Future<Output = Result<CountingWrite, DavWriteError>> + Send + 'a {
        bump(&self.counters.full_writes);
        std::future::ready(Ok(CountingWrite {
            written: 0,
            length: 0,
        }))
    }

    fn open_range_write<'a>(
        &'a self,
        _target: &'a Target,
        _mode: DavWriteMode<'a, Meta>,
        _options: DavWriteOptions,
    ) -> impl Future<Output = Result<CountingWrite, DavWriteError>> + Send + 'a {
        bump(&self.counters.range_writes);
        std::future::ready(Ok(CountingWrite {
            written: 0,
            length: self.file_length,
        }))
    }
}

impl DavLockSystem for Sink {
    type Target = Target;

    fn now(&self) -> Result<SystemTime, DavBackendError> {
        Ok(NOW)
    }

    fn lock<'a>(
        &'a self,
        request: DavLockAcquireRequest<'a, Target>,
    ) -> impl Future<Output = Result<DavLockAcquireResult, DavLockError>> + Send + 'a {
        let lock = DavLock {
            token: "urn:uuid:00000000-0000-0000-0000-000000000001".to_owned(),
            path: request.target().0.clone(),
            creator: Some(request.creator().clone()),
            owner: request.owner().cloned(),
            timeout_at: Some(NOW + request.timeout()),
            scope: request.scope(),
            depth: request.depth(),
        };
        std::future::ready(Ok(DavLockAcquireResult {
            lock,
            resource_before: aster_forge_utils::http_validators::Existence::Exists,
        }))
    }

    fn unlock<'a>(
        &'a self,
        _removal: DavLockRemoval<'a, Target>,
    ) -> impl Future<Output = Result<(), DavLockError>> + Send + 'a {
        std::future::ready(Ok(()))
    }

    fn refresh<'a>(
        &'a self,
        _renewal: DavLockRenewal<'a, Target>,
    ) -> impl Future<Output = Result<DavLock, DavLockError>> + Send + 'a {
        std::future::ready(Err(DavLockError::TokenMismatch))
    }

    fn discover<'a>(
        &'a self,
        _target: &'a Target,
    ) -> impl Future<Output = Result<Vec<DavLock>, DavBackendError>> + Send + 'a {
        bump(&self.counters.discover);
        std::future::ready(Ok(Vec::new()))
    }

    fn discover_members<'a>(
        &'a self,
        _collection: &'a Target,
    ) -> impl Future<Output = Result<Vec<DavLock>, DavBackendError>> + Send + 'a {
        bump(&self.counters.discover);
        std::future::ready(Ok(Vec::new()))
    }

    fn conflicting_locks<'a>(
        &'a self,
        _target: &'a Target,
        _depth: DavTreeDepth,
    ) -> impl Future<Output = Result<Vec<DavLock>, DavBackendError>> + Send + 'a {
        bump(&self.counters.discover);
        std::future::ready(Ok(Vec::new()))
    }
}

// --- Capabilities ----------------------------------------------------------------------------

pub(super) struct Provider;

impl DavClass1Support for Provider {}
impl DavClass2Support for Provider {}

impl DavPartialPutSupport for Provider {
    type Writes = Sink;
}

impl DavPrivateUpdateRangeSupport for Provider {
    type Writes = Sink;
}

impl DavCapabilityProvider for Provider {
    type Profile = DavWithPrivateUpdateRange<DavWithPartialPut<DavClass2Profile>>;
}

pub(super) fn snapshot(resource: DavResourceState) -> DavCapabilitySnapshot {
    let methods: &[DavMethod] = match resource {
        DavResourceState::Collection => &[
            DavMethod::Options,
            DavMethod::Propfind,
            DavMethod::Mkcol,
            DavMethod::Lock,
            DavMethod::Unlock,
        ],
        _ => &[
            DavMethod::Options,
            DavMethod::Propfind,
            DavMethod::Put,
            DavMethod::Patch,
            DavMethod::Lock,
            DavMethod::Unlock,
        ],
    };
    let mut declaration =
        DavCapabilityDeclaration::new(resource, DavMethodSet::from_methods(methods));
    declaration.compliance.class1 = true;
    declaration.locking = DavLockingCapability::Class2;
    if resource != DavResourceState::Collection {
        declaration.writes.partial_put = DavPartialPutCapability::ContentRangeBytes {
            precondition: DavWritePrecondition::Optional,
        };
        declaration.writes.private_update_range = DavPrivateUpdateRangeCapability::XUpdateRange {
            precondition: DavWritePrecondition::Optional,
        };
    }
    plan_capabilities::<Provider>(declaration).expect("capability declaration")
}

// --- Requests --------------------------------------------------------------------------------

pub(super) fn head(method: DavMethod, path: &str, headers: &[(&str, String)]) -> DavRequestHead {
    let origin: DavRequestOrigin = "https://dav.example".parse().expect("origin");
    let uri: Uri = path.parse().expect("uri");
    let target = DavRequestHead::parse_target(&uri, "", &origin).expect("target");
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        map.append(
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
    .expect("head")
}

pub(super) fn alice() -> DavPrincipal {
    DavPrincipal::Authenticated(DavPrincipalId::new("alice").expect("principal"))
}

/// `total` bytes in 64 KiB chunks of one static buffer: the body itself allocates nothing.
pub(super) fn body(total: u64) -> impl futures::Stream<Item = Result<Bytes, DavBodyError>> {
    static CHUNK: [u8; 64 * 1024] = [0; 64 * 1024];
    let chunks = total.div_ceil(CHUNK.len() as u64);
    futures::stream::iter((0..chunks).map(move |index| {
        let rest = total - index * CHUNK.len() as u64;
        let length = usize::try_from(rest.min(CHUNK.len() as u64)).expect("chunk length");
        Ok(Bytes::from_static(&CHUNK[..length]))
    }))
}

pub(super) fn run<T>(future: impl Future<Output = T>) -> T {
    futures::executor::block_on(future)
}

pub(super) fn expect_status(response: &DavResponse, expected: u16, scenario: &str) {
    assert_eq!(response.status.as_u16(), expected, "{scenario}");
}
