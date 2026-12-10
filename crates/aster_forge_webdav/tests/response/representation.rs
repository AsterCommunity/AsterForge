//! RFC 9110 §8.8.1 and §15.3.7: a response's validators describe exactly the bytes it sends.
//!
//! Each test replaces the resource between resolving the representation and opening its bytes.

use std::collections::HashMap;

use aster_forge_utils::http_range::HttpByteRange;

use super::*;

/// A stored file with immutable versions, like a content-addressed backend.
struct Store {
    versions: Mutex<HashMap<&'static str, &'static [u8]>>,
    current: Mutex<&'static str>,
}

impl Store {
    fn new(etag: &'static str, bytes: &'static [u8]) -> Self {
        Self {
            versions: Mutex::new(HashMap::from([(etag, bytes)])),
            current: Mutex::new(etag),
        }
    }

    fn put(&self, etag: &'static str, bytes: &'static [u8]) {
        self.versions.lock().unwrap().insert(etag, bytes);
        *self.current.lock().unwrap() = etag;
    }

    /// Deletes one version's bytes, like a retention cleanup.
    fn purge(&self, etag: &str) {
        self.versions.lock().unwrap().remove(etag);
    }

    fn resolve(&self) -> Version<'_> {
        let etag = *self.current.lock().unwrap();
        Version {
            store: self,
            etag,
            length: self.versions.lock().unwrap()[etag].len() as u64,
            after_open: None,
        }
    }
}

struct Version<'a> {
    store: &'a Store,
    etag: &'static str,
    length: u64,
    /// Runs after every open, to place a write between the parts of a multipart response.
    after_open: Option<fn(&Store)>,
}

impl DavMetaData for Version<'_> {
    fn len(&self) -> u64 {
        self.length
    }

    fn modified(&self) -> Result<SystemTime, aster_forge_webdav::ports::backend::DavBackendError> {
        Ok(representation_time())
    }

    fn is_dir(&self) -> bool {
        false
    }

    fn etag(&self) -> Option<String> {
        Some(self.etag.to_owned())
    }

    /// Every version has its own type, so a response shows which version it describes.
    fn content_type(&self) -> Option<&str> {
        (self.etag == "v2").then_some("image/png")
    }

    fn created(&self) -> Result<SystemTime, aster_forge_webdav::ports::backend::DavBackendError> {
        Ok(representation_time())
    }
}

impl DavRepresentation for Version<'_> {
    fn open(
        &self,
        range: Option<HttpByteRange>,
    ) -> impl Future<Output = Result<DavOpenedDownload, DavBackendError>> {
        let bytes = self.store.versions.lock().unwrap().get(self.etag).copied();
        if let Some(after_open) = self.after_open {
            after_open(self.store);
        }
        std::future::ready(
            bytes
                .ok_or(DavBackendError::new(DavBackendErrorKind::NotFound))
                .map(|bytes| {
                    let selected = range.map_or(bytes, |range| {
                        let start = usize::try_from(range.start()).unwrap();
                        let end = usize::try_from(range.end()).unwrap();
                        &bytes[start..=end]
                    });
                    DavOpenedDownload::new(
                        Box::pin(futures::stream::iter([Ok(Bytes::from_static(selected))])),
                        selected.len() as u64,
                    )
                }),
        )
    }
}

fn plan<'a>(
    version: Version<'a>,
    headers: &HeaderMap,
) -> aster_forge_webdav::wire::response::DavDownloadPlan<Version<'a>> {
    aster_forge_webdav::wire::response::plan_download_response_with_multi_range(
        headers,
        DavDownloadMethod::Get,
        version,
        generous_multi_range_policy(),
    )
    .expect("download plan")
}

fn headers(fields: &[(http::HeaderName, &'static str)]) -> HeaderMap {
    fields
        .iter()
        .map(|(name, value)| (name.clone(), HeaderValue::from_static(value)))
        .collect()
}

type Opened = Result<Option<DavOpenedDownload>, DavDownloadOpenError>;

fn open(download: aster_forge_webdav::wire::response::DavPlannedDownload<Version<'_>>) -> Opened {
    futures::executor::block_on(download.open())
}

fn text(opened: Opened) -> String {
    let stream = opened.expect("open").expect("body").stream;
    let chunks = futures::executor::block_on(stream.collect::<Vec<_>>());
    let bytes = chunks
        .into_iter()
        .flat_map(|chunk| chunk.expect("chunk").to_vec())
        .collect::<Vec<_>>();
    String::from_utf8(bytes).expect("text body")
}

#[test]
fn rfc9110_8_8_1_a_write_between_resolve_and_open_never_mixes_versions() {
    // The replacement has the same length, then a longer and a shorter one.
    for replacement in [b"2222222222".as_slice(), b"222222222222222", b"2222"] {
        for (range, status, expected) in [
            (None, StatusCode::OK, "1111111111"),
            (Some("bytes=2-5"), StatusCode::PARTIAL_CONTENT, "1111"),
        ] {
            let store = Store::new("v1", b"1111111111");
            let request = range.map_or_else(HeaderMap::new, |range| headers(&[(RANGE, range)]));
            let plan = plan(store.resolve(), &request);
            store.put("v2", replacement);

            assert_eq!(plan.response.status, status);
            assert_eq!(plan.response.headers[ETAG], "\"v1\"");
            assert_eq!(
                plan.response.headers[CONTENT_TYPE],
                "application/octet-stream"
            );
            assert_eq!(plan.download.representation().etag, "v1");
            assert_eq!(text(open(plan.download)), expected);
        }
    }
}

#[test]
fn rfc9110_15_3_7_2_a_write_between_part_opens_never_mixes_versions() {
    let store = Store::new("v1", b"1111111111");
    let version = Version {
        after_open: Some(|store| store.put("v2", b"2222222222")),
        ..store.resolve()
    };
    let plan = plan(version, &headers(&[(RANGE, "bytes=0-1,8-9")]));

    assert_eq!(plan.response.headers[ETAG], "\"v1\"");
    let body = text(open(plan.download));
    assert_eq!(body.matches("\r\n\r\n11\r\n--").count(), 2, "{body}");
    assert_eq!(store.resolve().etag, "v2");
}

/// RFC 4918 §12.1 forbids 412 without a conditional header and the resource still exists, so the
/// caller resolves and plans again. Each case shows the response that second plan selects.
#[test]
fn rfc4918_12_1_a_vanished_version_is_planned_again_from_the_current_one() {
    for (request, status, body) in [
        (headers(&[]), StatusCode::OK, Some("2222222222")),
        (
            headers(&[(RANGE, "bytes=0-1")]),
            StatusCode::PARTIAL_CONTENT,
            Some("22"),
        ),
        // RFC 9110 §13.1.1: the precondition is false now.
        (
            headers(&[(IF_MATCH, "\"v1\"")]),
            StatusCode::PRECONDITION_FAILED,
            None,
        ),
        // RFC 9110 §13.1.5: a stale If-Range ignores Range.
        (
            headers(&[(RANGE, "bytes=0-1"), (IF_RANGE, "\"v1\"")]),
            StatusCode::OK,
            Some("2222222222"),
        ),
    ] {
        let store = Store::new("v1", b"1111111111");
        let first = plan(store.resolve(), &request);
        store.put("v2", b"2222222222");
        store.purge("v1");
        assert!(matches!(
            open(first.download),
            Err(DavDownloadOpenError::RepresentationGone)
        ));

        let second = plan(store.resolve(), &request);
        assert_eq!(second.response.status, status);
        assert_eq!(second.response.headers[ETAG], "\"v2\"");
        if body.is_some() {
            // RFC 9110 §8.3: the type describes the version that is sent.
            assert_eq!(second.response.headers[CONTENT_TYPE], "image/png");
        }
        match body {
            Some(body) => assert_eq!(text(open(second.download)), body),
            None => assert!(open(second.download).expect("no open").is_none()),
        }
    }
}

#[test]
fn only_a_missing_version_is_reported_as_gone() {
    for kind in [
        DavBackendErrorKind::Forbidden,
        DavBackendErrorKind::Internal,
        DavBackendErrorKind::Unsupported,
    ] {
        let error = DavBackendError::new(kind);
        assert_eq!(
            DavDownloadOpenError::from(error.clone()),
            DavDownloadOpenError::Backend(error)
        );
    }
}
