//! Contract tests for response representation: entity tags, timestamps, and header emission.

use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aster_forge_webdav::{
    discovery::capability::{
        DavCapabilityDeclaration, DavCompatibilityCapabilities, DavComplianceClasses,
        DavLockingCapability, DavPrivateUpdateRangeCapability, DavResourceState,
        DavSearchCapabilities, DavWriteCapabilities, DavWritePrecondition, plan_capabilities,
    },
    methods::conditional::DavConditionalPlanError,
    methods::property::propfind_xml_error_response,
    ports::backend::{
        DavBackendError, DavBackendErrorKind, DavDownloadOpenError, DavMetaData, DavOpenedDownload,
        DavRepresentation,
    },
    wire::request::{DavMethod, DavMethodSet, DavRequestHead, DavRequestOrigin},
    wire::response::{
        DavBodyError, DavDownloadBody, DavDownloadMethod, DavDownloadPlanError,
        DavMultiRangeLimits, DavMultiRangePolicy, DavRangeLimitBehavior, DavResponseBody,
        backend_error_response, body_error_response, conditional_plan_error_response,
        method_not_allowed_response, options_response, protocol_error_response,
        range_not_satisfiable_response,
    },
    wire::xml::DavXmlError,
};
use bytes::Bytes;
use futures::{Stream, StreamExt};
use http::StatusCode;
use http::header::{
    ACCEPT_RANGES, ALLOW, CACHE_CONTROL, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE,
    CONTENT_TYPE, ETAG, IF_MATCH, IF_NONE_MATCH, IF_RANGE, LAST_MODIFIED, RANGE,
};
use http::{HeaderMap, HeaderValue, Uri};

#[path = "support/memory.rs"]
#[expect(
    dead_code,
    reason = "the shared backend serves the protocol suites; this one names its write port"
)]
mod memory;
#[path = "support/profile.rs"]
mod profile;
use profile::Unlimited;

fn representation_time() -> std::time::SystemTime {
    UNIX_EPOCH + Duration::from_secs(784_111_777)
}

fn full_download_body(expected_length: u64) -> DavDownloadBody {
    DavDownloadBody::Full { expected_length }
}

fn multi_range_policy(
    limits: DavMultiRangeLimits,
    coalesce_gap_bytes: u64,
    limit_behavior: DavRangeLimitBehavior,
) -> DavMultiRangePolicy {
    DavMultiRangePolicy::new(limits, coalesce_gap_bytes, limit_behavior)
}

fn generous_multi_range_policy() -> DavMultiRangePolicy {
    multi_range_policy(
        DavMultiRangeLimits::new(4096, 16, 16, u64::MAX, 16),
        0,
        DavRangeLimitBehavior::RangeNotSatisfiable,
    )
}

struct TestRepresentation {
    full: Result<u64, DavBackendErrorKind>,
    range: Result<u64, DavBackendErrorKind>,
    calls: AtomicUsize,
}

struct MultipartStreamSpec {
    declared_length: u64,
    chunks: VecDeque<Result<Bytes, DavBackendErrorKind>>,
    pending_polls: usize,
}

impl MultipartStreamSpec {
    fn bytes(declared_length: u64, chunks: &[&'static [u8]]) -> Self {
        Self {
            declared_length,
            chunks: chunks
                .iter()
                .map(|chunk| Ok(Bytes::from_static(chunk)))
                .collect(),
            pending_polls: 0,
        }
    }

    fn with_error(declared_length: u64, chunks: Vec<Result<Bytes, DavBackendErrorKind>>) -> Self {
        Self {
            declared_length,
            chunks: chunks.into(),
            pending_polls: 0,
        }
    }

    fn pending_then_bytes(declared_length: u64, chunks: &[&'static [u8]]) -> Self {
        Self {
            declared_length,
            chunks: chunks
                .iter()
                .map(|chunk| Ok(Bytes::from_static(chunk)))
                .collect(),
            pending_polls: 1,
        }
    }
}

struct MultipartRepresentation {
    opens: Mutex<VecDeque<Result<MultipartStreamSpec, DavBackendErrorKind>>>,
    ranges: Mutex<Vec<aster_forge_utils::http_range::HttpByteRange>>,
    dropped_streams: Arc<AtomicUsize>,
    polls: Arc<AtomicUsize>,
}

impl MultipartRepresentation {
    fn new(opens: Vec<Result<MultipartStreamSpec, DavBackendErrorKind>>) -> Self {
        Self {
            opens: Mutex::new(opens.into()),
            ranges: Mutex::new(Vec::new()),
            dropped_streams: Arc::new(AtomicUsize::new(0)),
            polls: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn opened_ranges(&self) -> Vec<aster_forge_utils::http_range::HttpByteRange> {
        self.ranges.lock().expect("range calls lock").clone()
    }
}

struct DropTrackedStream {
    chunks: VecDeque<Result<Bytes, DavBackendErrorKind>>,
    dropped_streams: Arc<AtomicUsize>,
    polls: Arc<AtomicUsize>,
    pending_polls: usize,
}

impl Stream for DropTrackedStream {
    type Item = Result<Bytes, DavBackendError>;

    fn poll_next(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        this.polls.fetch_add(1, Ordering::SeqCst);
        if this.pending_polls != 0 {
            this.pending_polls -= 1;
            context.waker().wake_by_ref();
            return Poll::Pending;
        }
        Poll::Ready(
            this.chunks
                .pop_front()
                .map(|item| item.map_err(DavBackendError::new)),
        )
    }
}

impl Drop for DropTrackedStream {
    fn drop(&mut self) {
        self.dropped_streams.fetch_add(1, Ordering::SeqCst);
    }
}

impl DavMetaData for &TestRepresentation {
    fn len(&self) -> u64 {
        20
    }

    fn modified(&self) -> Result<SystemTime, aster_forge_webdav::ports::backend::DavBackendError> {
        Ok(representation_time())
    }

    fn is_dir(&self) -> bool {
        false
    }

    fn etag(&self) -> Option<String> {
        None
    }

    fn created(&self) -> Result<SystemTime, aster_forge_webdav::ports::backend::DavBackendError> {
        Ok(representation_time())
    }
}

impl DavMetaData for &MultipartRepresentation {
    fn len(&self) -> u64 {
        20
    }

    fn modified(&self) -> Result<SystemTime, aster_forge_webdav::ports::backend::DavBackendError> {
        Ok(representation_time())
    }

    fn is_dir(&self) -> bool {
        false
    }

    fn etag(&self) -> Option<String> {
        None
    }

    fn content_type(&self) -> Option<&str> {
        Some("text/plain")
    }

    fn created(&self) -> Result<SystemTime, aster_forge_webdav::ports::backend::DavBackendError> {
        Ok(representation_time())
    }
}

impl TestRepresentation {
    fn opened(length: u64) -> DavOpenedDownload {
        DavOpenedDownload::new(Box::pin(futures::stream::empty()), length)
    }
}

impl DavRepresentation for &TestRepresentation {
    fn open(
        &self,
        range: Option<aster_forge_utils::http_range::HttpByteRange>,
    ) -> impl Future<Output = Result<DavOpenedDownload, DavBackendError>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let length = if range.is_some() {
            self.range
        } else {
            self.full
        };
        std::future::ready(
            length
                .map(TestRepresentation::opened)
                .map_err(DavBackendError::new),
        )
    }
}

impl DavRepresentation for &MultipartRepresentation {
    fn open(
        &self,
        range: Option<aster_forge_utils::http_range::HttpByteRange>,
    ) -> impl Future<Output = Result<DavOpenedDownload, DavBackendError>> {
        let Some(range) = range else {
            return std::future::ready(Err(DavBackendError::new(DavBackendErrorKind::Unsupported)));
        };
        self.ranges.lock().expect("range calls lock").push(range);
        let open = match self
            .opens
            .lock()
            .expect("open plans lock")
            .pop_front()
            .expect("one open plan per selected range")
        {
            Ok(open) => open,
            Err(kind) => return std::future::ready(Err(DavBackendError::new(kind))),
        };
        let stream = DropTrackedStream {
            chunks: open.chunks,
            dropped_streams: Arc::clone(&self.dropped_streams),
            polls: Arc::clone(&self.polls),
            pending_polls: open.pending_polls,
        };
        std::future::ready(Ok(DavOpenedDownload::new(
            Box::pin(stream),
            open.declared_length,
        )))
    }
}

/// Metadata of a representation whose bytes no test opens.
struct Metadata<'a> {
    length: u64,
    content_type: &'a str,
    etag: Option<&'a str>,
    modified: SystemTime,
}

impl DavMetaData for Metadata<'_> {
    fn len(&self) -> u64 {
        self.length
    }

    fn modified(&self) -> Result<SystemTime, aster_forge_webdav::ports::backend::DavBackendError> {
        Ok(self.modified)
    }

    fn is_dir(&self) -> bool {
        false
    }

    fn etag(&self) -> Option<String> {
        self.etag.map(str::to_owned)
    }

    fn content_type(&self) -> Option<&str> {
        Some(self.content_type)
    }

    fn created(&self) -> Result<SystemTime, aster_forge_webdav::ports::backend::DavBackendError> {
        Ok(self.modified)
    }
}

impl DavRepresentation for Metadata<'_> {
    fn open(
        &self,
        _range: Option<aster_forge_utils::http_range::HttpByteRange>,
    ) -> impl Future<Output = Result<DavOpenedDownload, DavBackendError>> {
        std::future::ready(Err(DavBackendError::new(DavBackendErrorKind::Unsupported)))
    }
}

/// What a test reads from a plan.
struct Planned {
    response: aster_forge_webdav::wire::response::DavResponse,
    body: DavDownloadBody,
}

impl From<aster_forge_webdav::wire::response::DavDownloadPlan<Metadata<'_>>> for Planned {
    fn from(plan: aster_forge_webdav::wire::response::DavDownloadPlan<Metadata<'_>>) -> Self {
        Self {
            response: plan.response,
            body: plan.download.body().clone(),
        }
    }
}

fn plan_download_response(
    headers: &HeaderMap,
    method: DavDownloadMethod,
    length: u64,
    content_type: &str,
    etag: Option<&str>,
    modified: SystemTime,
) -> Result<Planned, DavDownloadPlanError> {
    let representation = Metadata {
        length,
        content_type,
        etag,
        modified,
    };
    aster_forge_webdav::wire::response::plan_download_response(headers, method, representation)
        .map(Planned::from)
}

fn plan_download_response_with_multi_range(
    headers: &HeaderMap,
    method: DavDownloadMethod,
    length: u64,
    content_type: &str,
    etag: Option<&str>,
    modified: SystemTime,
    policy: DavMultiRangePolicy,
) -> Result<Planned, DavDownloadPlanError> {
    let representation = Metadata {
        length,
        content_type,
        etag,
        modified,
    };
    aster_forge_webdav::wire::response::plan_download_response_with_multi_range(
        headers,
        method,
        representation,
        policy,
    )
    .map(Planned::from)
}

/// Plans a GET of `representation`, with an optional `Range`.
fn plan_open<R: DavRepresentation>(
    representation: R,
    range: Option<&'static str>,
) -> aster_forge_webdav::wire::response::DavDownloadPlan<R> {
    let mut headers = HeaderMap::new();
    if let Some(range) = range {
        headers.insert(RANGE, HeaderValue::from_static(range));
    }
    aster_forge_webdav::wire::response::plan_download_response_with_multi_range(
        &headers,
        DavDownloadMethod::Get,
        representation,
        generous_multi_range_policy(),
    )
    .expect("download plan")
}

fn full_capability_snapshot() -> aster_forge_webdav::discovery::capability::DavCapabilitySnapshot {
    plan_capabilities::<Unlimited>(DavCapabilityDeclaration {
        resource: DavResourceState::File,
        versioning: aster_forge_webdav::discovery::capability::DavVersioningCapabilities {
            state: aster_forge_webdav::discovery::capability::DavVersioningState::CheckedIn,
            ..aster_forge_webdav::discovery::capability::DavVersioningCapabilities::default()
        },
        methods: DavMethodSet::from_methods(&[
            DavMethod::Options,
            DavMethod::Get,
            DavMethod::Put,
            DavMethod::Patch,
            DavMethod::Delete,
            DavMethod::Mkcol,
            DavMethod::Copy,
            DavMethod::Move,
            DavMethod::Propfind,
            DavMethod::Proppatch,
            DavMethod::Lock,
            DavMethod::Unlock,
            DavMethod::Report,
            DavMethod::VersionControl,
        ]),
        locking: DavLockingCapability::Class2,
        extensions: aster_forge_webdav::discovery::extension::DavExtensionSet::from_packages(&[
            aster_forge_webdav::discovery::extension::DavExtensionPackage::VersionControl,
        ]),
        search: DavSearchCapabilities::default(),
        compatibility: DavCompatibilityCapabilities {
            ms_author_via: true,
        },
        writes: DavWriteCapabilities {
            private_update_range: DavPrivateUpdateRangeCapability::XUpdateRange {
                precondition: DavWritePrecondition::RequireStrongIfMatch,
            },
            ..DavWriteCapabilities::default()
        },
        compliance: DavComplianceClasses {
            class1: true,
            class3: false,
        },
    })
    .expect("valid complete capability declaration")
}

#[path = "response/conditionals.rs"]
mod conditionals;
#[path = "response/downloads.rs"]
mod downloads;
#[path = "response/plans.rs"]
mod plans;
#[path = "response/representation.rs"]
mod representation;
