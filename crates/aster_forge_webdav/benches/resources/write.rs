//! PUT, Content-Range PUT, sabre PATCH, LOCK, MKCOL and GET, each run once through Forge.

#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    reason = "bench code: a panic fails the bench"
)]

use std::future::Future;
use std::sync::atomic::Ordering;
use std::time::{Duration, SystemTime};

use aster_forge_webdav::discovery::capability::DavResourceState;
use aster_forge_webdav::ports::backend::{
    DavBackendError, DavEntityTag, DavMetaData, DavRequestResource, DavResolve,
};
use aster_forge_webdav::wire::request::DavMethod;
use bytes::Bytes;
use http::HeaderMap;

use crate::backend::{Calls, NOW, Sink, alice, body, expect_status, head, run, snapshot};
use crate::heap::WRITTEN;

// --- Write scenarios -------------------------------------------------------------------------

pub(super) const GIB: u64 = 1024 * 1024 * 1024;
pub(super) const MIB: u64 = 1024 * 1024;

pub(super) fn put(total: u64) -> Calls {
    let sink = Sink::new(0);
    let snapshot = snapshot(DavResourceState::File);
    let head = head(
        DavMethod::Put,
        "/file",
        &[("Content-Length", total.to_string())],
    );
    let target = run(sink.resolve(head.target())).expect("resolve");
    let request = DavRequestResource::bind(&head, target).expect("bind");
    let response = run(aster_forge_webdav::methods::put::put(
        &sink,
        &sink,
        &request,
        alice(),
        &snapshot,
        body(total),
        "",
    ));
    expect_status(&response, 204, "put");
    assert_eq!(
        WRITTEN.swap(0, Ordering::Relaxed),
        total,
        "put: the whole body is written"
    );
    let calls = sink.counters.snapshot();
    assert_eq!(
        (calls.full_writes, calls.range_writes),
        (1, 0),
        "put: one full write and no range write"
    );
    calls
}

pub(super) fn content_range(total: u64) -> Calls {
    let sink = Sink::new(total);
    let snapshot = snapshot(DavResourceState::File);
    let head = head(
        DavMethod::Put,
        "/file",
        &[
            ("Content-Length", total.to_string()),
            ("Content-Range", format!("bytes 0-{}/{}", total - 1, total)),
        ],
    );
    let target = run(sink.resolve(head.target())).expect("resolve");
    let request = DavRequestResource::bind(&head, target).expect("bind");
    let response = run(aster_forge_webdav::methods::put::put(
        &sink,
        &sink,
        &request,
        alice(),
        &snapshot,
        body(total),
        "",
    ));
    expect_status(&response, 204, "content-range");
    assert_eq!(
        WRITTEN.swap(0, Ordering::Relaxed),
        total,
        "content-range: the whole body is written"
    );
    let calls = sink.counters.snapshot();
    assert_eq!(
        (calls.full_writes, calls.range_writes),
        (0, 1),
        "content-range: one range write and no full write"
    );
    calls
}

pub(super) fn patch(total: u64) -> Calls {
    let sink = Sink::new(total);
    let snapshot = snapshot(DavResourceState::File);
    let head = head(
        DavMethod::Patch,
        "/file",
        &[
            ("Content-Length", total.to_string()),
            (
                "Content-Type",
                "application/x-sabredav-partialupdate".to_owned(),
            ),
            ("X-Update-Range", "append".to_owned()),
        ],
    );
    let target = run(sink.resolve(head.target())).expect("resolve");
    let request = DavRequestResource::bind(&head, target).expect("bind");
    let response = run(aster_forge_webdav::methods::patch::patch(
        &sink,
        &sink,
        &request,
        alice(),
        &snapshot,
        body(total),
        "",
    ));
    expect_status(&response, 204, "patch");
    assert_eq!(
        WRITTEN.swap(0, Ordering::Relaxed),
        total,
        "patch: the whole body is written"
    );
    let calls = sink.counters.snapshot();
    assert_eq!(
        (calls.full_writes, calls.range_writes),
        (0, 1),
        "patch: one range write and no full write"
    );
    calls
}

pub(super) fn lock() -> Calls {
    let sink = Sink::new(10);
    let head = head(
        DavMethod::Lock,
        "/file",
        &[("Timeout", "Second-60".to_owned())],
    );
    let target = run(sink.resolve(head.target())).expect("resolve");
    let request = DavRequestResource::bind(&head, target).expect("bind");
    let body = br#"<?xml version="1.0"?><D:lockinfo xmlns:D="DAV:"><D:lockscope><D:exclusive/></D:lockscope><D:locktype><D:write/></D:locktype></D:lockinfo>"#;
    let response = run(aster_forge_webdav::methods::lock::lock(
        &sink,
        &sink,
        &request,
        alice(),
        body,
        Duration::from_hours(1),
        "",
    ));
    expect_status(&response, 200, "lock");
    sink.counters.snapshot()
}

pub(super) fn mkcol() -> Calls {
    let sink = Sink::new(0);
    let head = head(DavMethod::Mkcol, "/new/", &[]);
    let target = run(sink.resolve(head.target())).expect("resolve");
    let request = DavRequestResource::bind(&head, target).expect("bind");
    let response = run(aster_forge_webdav::methods::resource::mkcol(
        &sink,
        &sink,
        &request,
        alice(),
        "",
    ));
    expect_status(&response, 201, "mkcol");
    sink.counters.snapshot()
}

// --- GET -------------------------------------------------------------------------------------

/// A file of `length` bytes whose content is served from one static buffer.
pub(super) struct Representation {
    pub(super) length: u64,
}

impl DavMetaData for Representation {
    fn content_length(&self) -> u64 {
        self.length
    }

    fn modified(&self) -> Option<SystemTime> {
        Some(NOW)
    }

    fn is_dir(&self) -> bool {
        false
    }

    fn etag(&self) -> Option<DavEntityTag> {
        DavEntityTag::new("v1").ok()
    }
}

impl aster_forge_webdav::ports::backend::DavRepresentation for Representation {
    fn open(
        &self,
        _range: Option<aster_forge_utils::http_range::HttpByteRange>,
    ) -> impl Future<
        Output = Result<aster_forge_webdav::ports::backend::DavOpenedDownload, DavBackendError>,
    > + Send {
        let length = self.length;
        std::future::ready(Ok(aster_forge_webdav::ports::backend::DavOpenedDownload {
            stream: Box::pin(content(length)),
            expected_length: length,
        }))
    }
}

pub(super) fn content(
    total: u64,
) -> impl futures::Stream<Item = Result<Bytes, DavBackendError>> + Send {
    static CHUNK: [u8; 64 * 1024] = [0; 64 * 1024];
    let chunks = total.div_ceil(CHUNK.len() as u64);
    futures::stream::iter((0..chunks).map(move |index| {
        let rest = total - index * CHUNK.len() as u64;
        let length = usize::try_from(rest.min(CHUNK.len() as u64)).expect("chunk length");
        Ok(Bytes::from_static(&CHUNK[..length]))
    }))
}

/// GET of a `total`-byte file: plan, open, and drain the body as a transport would.
pub(super) fn get(total: u64) -> Calls {
    use futures::StreamExt;
    let plan = aster_forge_webdav::wire::response::plan_download_response(
        &HeaderMap::new(),
        aster_forge_webdav::wire::response::DavDownloadMethod::Get,
        Representation { length: total },
    )
    .expect("download plan");
    let opened = run(plan.download.open()).expect("open").expect("a body");
    let drained = run(opened.stream.fold(0_u64, |sum, chunk| async move {
        sum + chunk.expect("chunk").len() as u64
    }));
    assert_eq!(drained, total, "get: the whole representation is sent");
    Calls::default()
}
