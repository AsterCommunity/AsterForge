//! Placeholder hydration request and generation boundary contracts for cloud files services.
#![expect(
    clippy::arithmetic_side_effects,
    clippy::map_err_ignore,
    reason = "test code: a panic fails the test"
)]

mod support;

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use aster_forge_cloud_files_core::{
    Alignment, BackendResult, ByteRange, CloudBackendError, CloudBackendErrorKind,
    CloudContentBackend, ContentReadRange, ContentReadRequest, ContentReadResponse,
    HydrationCancellationOutcome, HydrationCoordinator, HydrationError, HydrationLimits,
    HydrationRequest, SessionGeneration,
};
use async_trait::async_trait;
use bytes::Bytes;

use support::{
    SyntheticBackend,
    hydration::{
        BlockingContentBackend, RecordingContentBackend, RevisionContent, revision,
        wait_until_started,
    },
};

fn generation(value: u64) -> SessionGeneration {
    SessionGeneration::new(value).expect("session generation fixture should be valid")
}

fn range(offset: u64, length: u64) -> ByteRange {
    ByteRange::new(offset, length).expect("range fixture should be valid")
}

fn content_fixture() -> (SyntheticBackend, RevisionContent) {
    let backend = SyntheticBackend::full();
    let file = backend.moved_file();
    let revision = file
        .content()
        .expect("synthetic file should have content metadata")
        .revision()
        .clone();
    (
        backend,
        RevisionContent {
            revision,
            bytes: Bytes::from_static(b"0123456789abcdef"),
        },
    )
}

fn request(
    backend: &SyntheticBackend,
    revision: aster_forge_cloud_files_core::ContentRevision,
    offset: u64,
    length: u64,
    alignment: u64,
    session: SessionGeneration,
) -> HydrationRequest {
    HydrationRequest::range(
        backend.moved_file().key().clone(),
        revision,
        16,
        range(offset, length),
        Alignment::new(alignment).expect("alignment fixture should be valid"),
        session,
    )
}

struct FailingContentBackend {
    requests: AtomicUsize,
    error: CloudBackendError,
}

impl FailingContentBackend {
    fn new(error: CloudBackendError) -> Self {
        Self {
            requests: AtomicUsize::new(0),
            error,
        }
    }

    fn requests(&self) -> usize {
        self.requests.load(Ordering::Acquire)
    }
}

#[async_trait]
impl CloudContentBackend for FailingContentBackend {
    async fn read_content(
        &self,
        _request: &ContentReadRequest,
    ) -> BackendResult<ContentReadResponse> {
        self.requests.fetch_add(1, Ordering::AcqRel);
        Err(self.error.clone())
    }
}

#[derive(Clone, Copy)]
enum ResponseFault {
    WrongOffset,
    WrongTotalSize,
    ShortRange,
    LongRange,
    ShortWhole,
}

struct FaultyContentBackend {
    fault: ResponseFault,
}

#[async_trait]
impl CloudContentBackend for FaultyContentBackend {
    async fn read_content(
        &self,
        request: &ContentReadRequest,
    ) -> BackendResult<ContentReadResponse> {
        let (offset, byte_len, total_size) = match (self.fault, request.read_range()) {
            (ResponseFault::WrongOffset, ContentReadRange::Range(range)) => {
                (range.offset() - 1, range.length(), request.expected_size())
            }
            (ResponseFault::WrongTotalSize, ContentReadRange::Range(range)) => {
                (range.offset(), range.length(), request.expected_size() + 1)
            }
            (ResponseFault::ShortRange, ContentReadRange::Range(range)) => {
                (range.offset(), range.length() - 1, request.expected_size())
            }
            (ResponseFault::LongRange, ContentReadRange::Range(range)) => {
                (range.offset(), range.length() + 1, request.expected_size())
            }
            (ResponseFault::ShortWhole, ContentReadRange::Whole) => {
                (0, request.expected_size() - 1, request.expected_size())
            }
            _ => unreachable!("fault fixture must match the request shape"),
        };
        ContentReadResponse::new(
            request.revision().clone(),
            offset,
            Bytes::from(vec![
                b'x';
                usize::try_from(byte_len)
                    .expect("fixture length fits usize")
            ]),
            total_size,
        )
        .map_err(|_| CloudBackendError::new(CloudBackendErrorKind::InvalidResponse))
    }
}

#[path = "contract_hydration/cancellation.rs"]
mod cancellation;
#[path = "contract_hydration/limits.rs"]
mod limits;
#[path = "contract_hydration/ranges.rs"]
mod ranges;
#[path = "contract_hydration/sharing.rs"]
mod sharing;
