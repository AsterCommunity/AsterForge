//! Contract tests for response representation: entity tags, timestamps, and header emission.

use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aster_forge_webdav::{
    DavBackendError, DavBackendErrorKind, DavBodyError, DavCapabilityDeclaration,
    DavCompatibilityCapabilities, DavComplianceClasses, DavConditionalPlanError, DavDownloadBody,
    DavDownloadOpenError, DavDownloadPlanError, DavDownloadSource, DavLockingCapability,
    DavMetaData, DavMethod, DavMethodSet, DavMultiRangeLimits, DavMultiRangePolicy,
    DavOpenedDownload, DavPatchBodyPolicy, DavPatchCapability, DavPatchFormat, DavPath,
    DavRangeLimitBehavior, DavRequestHead, DavRequestOrigin, DavResourceState, DavResponseBody,
    DavSearchCapabilities, DavWriteCapabilities, DavWritePrecondition, DavXmlError,
    backend_error_response, body_error_response, conditional_plan_error_response,
    method_not_allowed_response, open_download, options_response, plan_capabilities,
    plan_download_response, plan_download_response_with_multi_range, propfind_xml_error_response,
    protocol_error_response, range_not_satisfiable_response,
};
use bytes::Bytes;
use futures::{Stream, StreamExt};
use http::StatusCode;
use http::header::{
    ACCEPT_RANGES, ALLOW, CACHE_CONTROL, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE,
    CONTENT_TYPE, ETAG, IF_MATCH, IF_NONE_MATCH, IF_RANGE, LAST_MODIFIED, RANGE,
};
use http::{HeaderMap, HeaderValue, Uri};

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

struct TestDownloadSource {
    full: Result<u64, DavBackendErrorKind>,
    range: Result<u64, DavBackendErrorKind>,
    calls: AtomicUsize,
}

struct TestDownloadMetadata;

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

struct MultipartDownloadSource {
    opens: Mutex<VecDeque<Result<MultipartStreamSpec, DavBackendErrorKind>>>,
    ranges: Mutex<Vec<aster_forge_utils::http_range::HttpByteRange>>,
    dropped_streams: Arc<AtomicUsize>,
    polls: Arc<AtomicUsize>,
}

impl MultipartDownloadSource {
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

impl DavMetaData for TestDownloadMetadata {
    fn len(&self) -> u64 {
        0
    }

    fn modified(&self) -> Result<SystemTime, aster_forge_webdav::FsError> {
        Ok(UNIX_EPOCH)
    }

    fn is_dir(&self) -> bool {
        false
    }

    fn etag(&self) -> Option<String> {
        None
    }

    fn created(&self) -> Result<SystemTime, aster_forge_webdav::FsError> {
        Ok(UNIX_EPOCH)
    }
}

impl TestDownloadSource {
    fn opened(length: u64) -> DavOpenedDownload {
        DavOpenedDownload::new(Box::pin(futures::stream::empty()), length)
    }
}

impl DavDownloadSource for TestDownloadSource {
    type Metadata = TestDownloadMetadata;

    fn metadata<'a>(
        &'a self,
        _path: &'a DavPath,
    ) -> impl Future<Output = Result<Self::Metadata, DavBackendError>> {
        std::future::ready(Err(DavBackendError::new(DavBackendErrorKind::Internal)))
    }

    fn open_full<'a>(
        &'a self,
        _path: &'a DavPath,
    ) -> impl Future<Output = Result<DavOpenedDownload, DavBackendError>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        std::future::ready(self.full.map(Self::opened).map_err(DavBackendError::new))
    }

    fn open_range<'a>(
        &'a self,
        _path: &'a DavPath,
        _range: aster_forge_utils::http_range::HttpByteRange,
    ) -> impl Future<Output = Result<DavOpenedDownload, DavBackendError>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        std::future::ready(self.range.map(Self::opened).map_err(DavBackendError::new))
    }
}

impl DavDownloadSource for MultipartDownloadSource {
    type Metadata = TestDownloadMetadata;

    fn metadata<'a>(
        &'a self,
        _path: &'a DavPath,
    ) -> impl Future<Output = Result<Self::Metadata, DavBackendError>> {
        std::future::ready(Err(DavBackendError::new(DavBackendErrorKind::Internal)))
    }

    fn open_full<'a>(
        &'a self,
        _path: &'a DavPath,
    ) -> impl Future<Output = Result<DavOpenedDownload, DavBackendError>> {
        std::future::ready(Err(DavBackendError::new(DavBackendErrorKind::Unsupported)))
    }

    fn open_range<'a>(
        &'a self,
        _path: &'a DavPath,
        range: aster_forge_utils::http_range::HttpByteRange,
    ) -> impl Future<Output = Result<DavOpenedDownload, DavBackendError>> {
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

fn full_capability_snapshot() -> aster_forge_webdav::DavCapabilitySnapshot {
    static PATCH_FORMATS: [DavPatchFormat; 1] = [DavPatchFormat {
        media_type: "application/merge-patch+json",
        body_policy: DavPatchBodyPolicy::Bounded { maximum: 4096 },
        precondition: DavWritePrecondition::RequireStrongIfMatch,
    }];
    plan_capabilities(DavCapabilityDeclaration {
        resource: DavResourceState::File,
        versioning: aster_forge_webdav::DavVersioningCapabilities {
            state: aster_forge_webdav::DavVersioningState::CheckedIn,
            ..aster_forge_webdav::DavVersioningCapabilities::default()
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
        extensions: aster_forge_webdav::DavExtensionSet::from_packages(&[
            aster_forge_webdav::DavExtensionPackage::VersionControl,
        ]),
        search: DavSearchCapabilities::default(),
        compatibility: DavCompatibilityCapabilities {
            ms_author_via: true,
        },
        writes: DavWriteCapabilities {
            patch: DavPatchCapability::Formats(&PATCH_FORMATS),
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
