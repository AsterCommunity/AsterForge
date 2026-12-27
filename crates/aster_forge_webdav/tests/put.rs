//! PUT runs in Forge ([RFC 9110 §9.3.4](https://www.rfc-editor.org/rfc/rfc9110#section-9.3.4),
//! [RFC 4918 §9.7](https://www.rfc-editor.org/rfc/rfc4918#section-9.7)).
//!
//! Every test sends a request through [`put`] to an in-memory backend that only implements the
//! ports, and checks the response and the port calls against the cited text. The planner's own
//! rules (ranges, versioning, validators) are unit tests of `methods::put`.

#![expect(
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use aster_forge_webdav::{
    discovery::capability::{
        DavCapabilityDeclaration, DavCapabilitySnapshot, DavResourceState, plan_capabilities,
    },
    methods::put::put,
    path::DavPath,
    ports::backend::{
        DavBackendError, DavBackendErrorKind, DavEntityTag, DavFileSystem, DavLockScope,
        DavMetaData, DavNoRangeWrite, DavRequestResource, DavResolve, DavResolveError,
        DavWriteError, DavWriteHandle, DavWriteMode, DavWriteOptions, DavWriteSystem,
    },
    ports::credential::{DavMutationCredentials, DavPrincipal, DavPrincipalId},
    wire::headers::DavTreeDepth,
    wire::request::{DavMethod, DavMethodSet, DavRequestHead, DavRequestOrigin},
    wire::response::{DavBodyError, DavResponse, DavResponseBody},
};
use bytes::Bytes;
use futures::executor::block_on;
use http::StatusCode;
use http::header::{HeaderMap, HeaderName, HeaderValue};
use std::future::Future;
use std::sync::{Arc, Mutex};

#[path = "support/profile.rs"]
mod profile;
use profile::Unlimited;

#[path = "support/memory.rs"]
#[expect(
    dead_code,
    reason = "the shared backend's lock and MKCOL helpers serve the other suites"
)]
mod memory;

use memory::{Call, Memory, held};

const PREFIX: &str = "/webdav";
const NO_CALLS: [Call; 0] = [];

fn alice() -> DavPrincipal {
    DavPrincipal::Authenticated(DavPrincipalId::new("alice").expect("principal id"))
}

fn snapshot(methods: &[DavMethod]) -> DavCapabilitySnapshot {
    plan_capabilities::<Unlimited>(DavCapabilityDeclaration::new(
        DavResourceState::File,
        DavMethodSet::from_methods(methods),
    ))
    .expect("capability snapshot")
}

fn send(
    memory: &Memory,
    path: &str,
    headers: &[(&str, &str)],
    body: Vec<Result<&'static [u8], DavBodyError>>,
) -> DavResponse {
    send_with(
        memory,
        &snapshot(&[DavMethod::Options, DavMethod::Put]),
        path,
        headers,
        body,
    )
}

fn send_with(
    memory: &Memory,
    snapshot: &DavCapabilitySnapshot,
    path: &str,
    headers: &[(&str, &str)],
    body: Vec<Result<&'static [u8], DavBodyError>>,
) -> DavResponse {
    let origin = "https://dav.example"
        .parse::<DavRequestOrigin>()
        .expect("origin");
    let uri: http::Uri = format!("{PREFIX}{path}").parse().expect("request URI");
    let target = DavRequestHead::parse_target(&uri, PREFIX, &origin).expect("request target");
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        map.append(
            HeaderName::from_bytes(name.as_bytes()).expect("header name"),
            HeaderValue::from_str(value).expect("header value"),
        );
    }
    let head = DavRequestHead::parse_known_method(
        DavMethod::Put,
        &target,
        &map,
        aster_forge_webdav::wire::headers::DavPropfindDepthPolicy::AllowInfinity,
    )
    .expect("request head");
    let body = futures::stream::iter(body.into_iter().map(|chunk| chunk.map(Bytes::from_static)));
    block_on(async {
        let resolved = memory
            .resolve(head.target())
            .await
            .expect("the memory backend resolves every path");
        let request = DavRequestResource::bind(&head, resolved).expect("the request's own path");
        put(memory, memory, &request, alice(), snapshot, body, PREFIX).await
    })
}

fn header<'a>(response: &'a DavResponse, name: &str) -> Option<&'a str> {
    response
        .headers
        .get(name)
        .map(|value| value.to_str().expect("ASCII header"))
}

fn body(response: &DavResponse) -> String {
    match &response.body {
        DavResponseBody::Bytes(bytes) => String::from_utf8(bytes.to_vec()).expect("UTF-8 body"),
        _ => String::new(),
    }
}

fn opened(mode: &str, path: &str) -> Call {
    Call::OpenWrite {
        path: path.to_owned(),
        mode: mode.to_owned(),
        expected_length: None,
    }
}

/// RFC 9110 §9.3.4: "If the target resource does not have a current representation and the PUT
/// successfully creates one, then the origin server MUST inform the user agent by sending a 201
/// (Created) response"; a replaced representation is 204. The bytes are committed by `finish`
/// only.
#[test]
fn rfc9110_9_3_4_put_creates_with_201_and_replaces_with_204() {
    let memory = Memory::new(&["/docs"], &["/docs/a.txt"]);
    let created = send(
        &memory,
        "/docs/new.txt",
        &[],
        vec![Ok(b"hello "), Ok(b"world")],
    );
    assert_eq!(created.status, StatusCode::CREATED);
    assert_eq!(
        header(&created, "Content-Location"),
        Some("/webdav/docs/new.txt")
    );
    assert_eq!(
        memory.file("/docs/new.txt").map(|(_, bytes)| bytes),
        Some(b"hello world".to_vec())
    );
    assert_eq!(
        memory.calls(),
        [
            opened("CreateOrReplace", "/docs/new.txt"),
            Call::Write { bytes: 6 },
            Call::Write { bytes: 5 },
            Call::Finish,
        ]
    );

    let replaced = send(&memory, "/docs/a.txt", &[], vec![Ok(b"v2")]);
    assert_eq!(replaced.status, StatusCode::NO_CONTENT);
    assert_eq!(
        memory.file("/docs/a.txt").map(|(_, bytes)| bytes),
        Some(b"v2".to_vec())
    );
}

/// RFC 4918 §9.7.1: "A PUT that would result in the creation of a resource without an
/// appropriately scoped parent collection MUST fail with a 409 (Conflict)." A parent that is a
/// file is no collection either. RFC 9110 §13.2.1: that answer comes before preconditions, so an
/// `If-Match` does not turn it into 412.
#[test]
fn rfc4918_9_7_1_put_without_a_parent_collection_is_409() {
    let memory = Memory::new(&[], &["/file.txt"]);
    for (path, headers) in [
        ("/missing/new.txt", &[][..]),
        ("/file.txt/new.txt", &[][..]),
        ("/missing/new.txt", &[("If-Match", "\"v1\"")][..]),
    ] {
        let response = send(&memory, path, headers, vec![Ok(b"x")]);
        assert_eq!(response.status, StatusCode::CONFLICT, "{path} {headers:?}");
    }
    assert_eq!(memory.calls(), NO_CALLS);
}

/// RFC 4918 §9.7.2: "A PUT request to an existing collection MAY be treated as an error (405
/// Method Not Allowed)." Forge chooses 405; a collection has no representation to replace. A PUT
/// the product does not declare is 405 too (RFC 9110 §15.5.6), with the `Allow` it declared.
#[test]
fn rfc4918_9_7_2_put_to_a_collection_or_undeclared_is_405() {
    let memory = Memory::new(&["/docs"], &["/a.txt"]);
    let collection = send(&memory, "/docs/", &[], vec![Ok(b"x")]);
    assert_eq!(collection.status, StatusCode::METHOD_NOT_ALLOWED);

    let undeclared = send_with(
        &memory,
        &snapshot(&[DavMethod::Options, DavMethod::Get]),
        "/a.txt",
        &[],
        vec![Ok(b"x")],
    );
    assert_eq!(undeclared.status, StatusCode::METHOD_NOT_ALLOWED);
    assert!(header(&undeclared, "Allow").is_some());
    assert_eq!(memory.calls(), NO_CALLS);
}

/// RFC 9110 §13.1.1 and §13.1.2: a false `If-Match` or `If-None-Match` is 412 before anything is
/// written. A true one binds the write to what it was evaluated against: Forge opens it with the
/// mode it implies, carrying the evaluated metadata, so the backend re-checks it where it commits.
#[test]
fn rfc9110_13_1_put_preconditions_are_412_or_bind_the_write() {
    for (path, headers, status, open) in [
        (
            "/a.txt",
            &[("If-Match", "\"other\"")][..],
            StatusCode::PRECONDITION_FAILED,
            None,
        ),
        (
            "/a.txt",
            &[("If-None-Match", "*")][..],
            StatusCode::PRECONDITION_FAILED,
            None,
        ),
        (
            "/a.txt",
            &[("If-Match", "\"v1\"")][..],
            StatusCode::NO_CONTENT,
            Some(opened("ReplaceUnchanged(v1)", "/a.txt")),
        ),
        (
            "/new.txt",
            &[("If-None-Match", "*")][..],
            StatusCode::CREATED,
            Some(opened("CreateOnly", "/new.txt")),
        ),
        (
            "/a.txt",
            &[("If-Unmodified-Since", "Fri, 01 Jan 2100 00:00:00 GMT")][..],
            StatusCode::NO_CONTENT,
            Some(opened("ReplaceUnchanged(v1)", "/a.txt")),
        ),
    ] {
        let memory = Memory::new(&[], &["/a.txt"]);
        let response = send(&memory, path, headers, vec![Ok(b"x")]);
        assert_eq!(response.status, status, "{headers:?}");
        assert_eq!(memory.calls().first().cloned(), open.clone(), "{headers:?}");
    }
}

/// RFC 4918 §10.4: a PUT evaluates its `If` header; a false one is 412 and nothing is written.
#[test]
fn rfc4918_10_4_a_false_if_header_is_412() {
    let memory = Memory::new(&[], &["/a.txt"]);
    let response = send(
        &memory,
        "/a.txt",
        &[("If", "([\"other\"])")],
        vec![Ok(b"x")],
    );
    assert_eq!(response.status, StatusCode::PRECONDITION_FAILED);
    assert_eq!(memory.calls(), NO_CALLS);
}

/// RFC 4918 §7.4 and §7.5: a locked resource is changed only with its lock's token, and a new
/// member only with the token of its parent's lock. Without it, 423 with
/// `DAV:lock-token-submitted` naming the lock root (§16), and the backend is not asked.
#[test]
fn rfc4918_7_4_put_needs_the_tokens_of_the_locks_it_meets() {
    let memory = Memory::new(&["/docs"], &["/docs/a.txt"]);
    memory.hold(held(
        "urn:uuid:file",
        "/docs/a.txt",
        "alice",
        DavLockScope::Exclusive,
        DavTreeDepth::Zero,
    ));
    memory.hold(held(
        "urn:uuid:parent",
        "/docs/",
        "alice",
        DavLockScope::Shared,
        DavTreeDepth::Zero,
    ));
    for (path, root) in [
        ("/docs/a.txt", "/webdav/docs/a.txt"),
        ("/docs/new.txt", "/webdav/docs/"),
    ] {
        let response = send(&memory, path, &[], vec![Ok(b"x")]);
        assert_eq!(response.status, StatusCode::LOCKED, "{path}");
        let xml = body(&response);
        assert!(xml.contains("lock-token-submitted"), "{xml}");
        assert!(xml.contains(root), "{xml}");
    }
    assert_eq!(memory.calls(), NO_CALLS);

    let replaced = send(
        &memory,
        "/docs/a.txt",
        &[("If", "(<urn:uuid:file>)")],
        vec![Ok(b"x")],
    );
    assert_eq!(replaced.status, StatusCode::NO_CONTENT);
    let created = send(
        &memory,
        "/docs/new.txt",
        &[("If", "</webdav/docs/> (<urn:uuid:parent>)")],
        vec![Ok(b"x")],
    );
    assert_eq!(created.status, StatusCode::CREATED);
}

/// A body that fails to arrive abandons the write: nothing is committed, the handle is aborted,
/// and the response is the body error's (400).
#[test]
fn a_body_that_fails_to_read_abandons_the_write() {
    let memory = Memory::new(&[], &[]);
    let response = send(
        &memory,
        "/new.txt",
        &[],
        vec![Ok(b"part"), Err(DavBodyError::ReadFailed)],
    );
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert_eq!(memory.file("/new.txt"), None);
    assert_eq!(
        memory.calls(),
        [
            opened("CreateOrReplace", "/new.txt"),
            Call::Write { bytes: 4 },
            Call::Abort,
        ]
    );
}

/// The commit's own refusal answers like the check before it: a lock that appeared is 423, a
/// precondition that no longer holds 412 (RFC 9110 §13.1.1), an exceeded quota 507 (RFC 4331 §6).
#[test]
fn a_refused_commit_answers_like_the_check_before_it() {
    for (failure, status) in [
        (
            DavWriteError::PreconditionFailed,
            StatusCode::PRECONDITION_FAILED,
        ),
        (
            DavBackendError::new(DavBackendErrorKind::QuotaExceeded).into(),
            StatusCode::INSUFFICIENT_STORAGE,
        ),
    ] {
        let mut memory = Memory::new(&[], &["/a.txt"]);
        memory.finish_failure = Some(failure.clone());
        let response = send(&memory, "/a.txt", &[], vec![Ok(b"x")]);
        assert_eq!(response.status, status, "{failure:?}");
        assert_eq!(
            memory.file("/a.txt").map(|(etag, _)| etag),
            Some("v1".to_owned())
        );
    }
}

/// `Content-Length` is passed to the backend as the planned length, so it can refuse an
/// oversized write before reading it.
#[test]
fn the_declared_length_reaches_the_backend() {
    let memory = Memory::new(&[], &[]);
    let response = send(
        &memory,
        "/new.txt",
        &[("Content-Length", "3")],
        vec![Ok(b"abc")],
    );
    assert_eq!(response.status, StatusCode::CREATED);
    assert_eq!(
        memory.calls().first(),
        Some(&Call::OpenWrite {
            path: "/new.txt".to_owned(),
            mode: "CreateOrReplace".to_owned(),
            expected_length: Some(3),
        })
    );
}

/// RFC 9110 §13.1.1: `If-Match` exists to prevent the lost update, so a precondition that held
/// when it was evaluated must still hold where the write commits. Another request commits v9
/// between Forge's read of the metadata and the write, or while the body uploads (between the last
/// chunk and `finish`, which only the commit's own check sees): the conditional PUT is 412 and
/// writes nothing. The `If` header's entity tag (RFC 4918 §10.4) binds the same way. A PUT
/// without preconditions replaces whatever is there.
#[test]
fn rfc9110_13_1_1_a_change_after_the_evaluation_is_412_and_writes_nothing() {
    for during_upload in [false, true] {
        for headers in [&[("If-Match", "\"v1\"")][..], &[("If", "([\"v1\"])")][..]] {
            let mut memory = Memory::new(&[], &["/a.txt"]);
            if during_upload {
                memory.commit_during_upload = Some("v9");
            } else {
                memory.concurrent_commit = Some("v9");
            }
            let response = send(&memory, "/a.txt", headers, vec![Ok(b"mine")]);
            assert_eq!(
                response.status,
                StatusCode::PRECONDITION_FAILED,
                "{headers:?}, during the upload: {during_upload}"
            );
            assert_eq!(
                memory.file("/a.txt"),
                Some(("v9".to_owned(), b"concurrent".to_vec())),
                "{headers:?}, during the upload: {during_upload}"
            );
        }

        let mut memory = Memory::new(&[], &["/a.txt"]);
        if during_upload {
            memory.commit_during_upload = Some("v9");
        } else {
            memory.concurrent_commit = Some("v9");
        }
        let response = send(&memory, "/a.txt", &[], vec![Ok(b"mine")]);
        assert_eq!(response.status, StatusCode::NO_CONTENT);
        assert_eq!(
            memory.file("/a.txt").map(|(_, bytes)| bytes),
            Some(b"mine".to_vec())
        );
    }
}

/// RFC 9110 §13.2.1: "failures that can be detected before significant processing occurs take
/// precedence over the evaluation of preconditions". A locked resource is 423 whatever its
/// preconditions say; the lock's tokens count as submitted either way (RFC 4918 §10.4.1).
#[test]
fn rfc9110_13_2_1_a_lock_refusal_precedes_the_preconditions() {
    let memory = Memory::new(&[], &["/a.txt"]);
    memory.hold(held(
        "urn:uuid:bob",
        "/a.txt",
        "bob",
        DavLockScope::Exclusive,
        DavTreeDepth::Zero,
    ));
    for headers in [
        &[("If-Match", "\"other\"")][..],
        &[("If", "([\"other\"])")][..],
    ] {
        let response = send(&memory, "/a.txt", headers, vec![Ok(b"x")]);
        assert_eq!(response.status, StatusCode::LOCKED, "{headers:?}");
    }
    assert_eq!(memory.calls(), NO_CALLS);
}

/// RFC 9110 §15.5.6: a PUT the resource does not declare is 405, before the backend is read.
#[test]
fn rfc9110_15_5_6_an_undeclared_put_reads_nothing() {
    let mut memory = Memory::new(&[], &[]);
    // Every read would fail: the 405 must come first.
    memory.failure = Some(DavBackendErrorKind::Internal);
    let response = send_with(
        &memory,
        &snapshot(&[DavMethod::Options, DavMethod::Get]),
        "/missing/new.txt",
        &[],
        vec![Ok(b"x")],
    );
    assert_eq!(response.status, StatusCode::METHOD_NOT_ALLOWED);
}

/// [RFC 4331 §6](https://www.rfc-editor.org/rfc/rfc4331#section-6): a PUT that "fails because it
/// would exceed their quota" is 507, and "the server SHOULD include an XML error body ... with the
/// appropriate precondition tag", `DAV:quota-not-exceeded`. The quota refusal comes from the
/// transaction that commits, and the stored representation stays.
#[test]
fn rfc4331_6_a_put_over_quota_is_507_with_quota_not_exceeded() {
    let mut memory = Memory::new(&[], &["/a.txt"]);
    memory.finish_failure = Some(DavBackendError::new(DavBackendErrorKind::QuotaExceeded).into());
    let response = send(&memory, "/a.txt", &[], vec![Ok(b"x")]);
    assert_eq!(response.status, StatusCode::INSUFFICIENT_STORAGE);
    let xml = body(&response);
    assert!(xml.contains("<D:error"), "{xml}");
    assert!(xml.contains("<D:quota-not-exceeded/>"), "{xml}");
    assert_eq!(
        memory.file("/a.txt").map(|(etag, _)| etag),
        Some("v1".to_owned())
    );
}

/// [RFC 4918 §11.5](https://www.rfc-editor.org/rfc/rfc4918#section-11.5): a server limit that is
/// neither quota nor disk is a plain 507, "unable to store the representation", with no RFC 4331
/// precondition: neither `DAV:quota-not-exceeded` nor `DAV:sufficient-disk-space` holds.
#[test]
fn rfc4918_11_5_a_put_over_a_storage_limit_is_a_plain_507() {
    let mut memory = Memory::new(&[], &["/a.txt"]);
    memory.finish_failure = Some(DavBackendError::new(DavBackendErrorKind::StorageLimit).into());
    let response = send(&memory, "/a.txt", &[], vec![Ok(b"x")]);
    assert_eq!(response.status, StatusCode::INSUFFICIENT_STORAGE);
    assert!(
        matches!(response.body, DavResponseBody::Empty),
        "{}",
        body(&response)
    );
}

/// A write backend whose [`DavWriteSystem::Version`] is not its metadata type: the version is a
/// snapshot string derived from the metadata, or nothing when `provides_version` is off.
struct VersionedWrite {
    inner: Memory,
    provides_version: bool,
    seen: Arc<Mutex<Option<String>>>,
}

struct VersionedMeta {
    inner: memory::Meta,
    version: String,
}

impl DavMetaData for VersionedMeta {
    fn content_length(&self) -> u64 {
        self.inner.content_length()
    }

    fn modified(&self) -> Option<std::time::SystemTime> {
        self.inner.modified()
    }

    fn is_dir(&self) -> bool {
        self.inner.is_dir()
    }

    fn etag(&self) -> Option<DavEntityTag> {
        self.inner.etag()
    }
}

impl DavResolve for VersionedWrite {
    type Target = memory::PathTarget;

    fn resolve<'a>(
        &'a self,
        path: &'a DavPath,
    ) -> impl Future<Output = Result<Self::Target, DavResolveError>> + Send + 'a {
        self.inner.resolve(path)
    }
}

impl DavFileSystem for VersionedWrite {
    type Metadata = VersionedMeta;

    async fn metadata<'a>(
        &'a self,
        target: &'a memory::PathTarget,
    ) -> Result<Self::Metadata, DavBackendError> {
        let inner = self.inner.metadata(target).await?;
        let version = format!("snapshot:{}", inner.etag.clone().unwrap_or_default());
        Ok(VersionedMeta { inner, version })
    }

    fn create_dir<'a>(
        &'a self,
        target: &'a memory::PathTarget,
        credentials: DavMutationCredentials,
    ) -> impl Future<Output = Result<(), DavWriteError>> + Send + 'a {
        self.inner.create_dir(target, credentials)
    }
}

struct RecordingWrite;

impl DavWriteHandle for RecordingWrite {
    fn write_bytes(
        &mut self,
        _buf: Bytes,
    ) -> impl Future<Output = Result<(), DavBackendError>> + Send + '_ {
        std::future::ready(Ok(()))
    }

    fn finish(self) -> impl Future<Output = Result<(), DavWriteError>> + Send {
        std::future::ready(Ok(()))
    }

    fn abort(self) -> impl Future<Output = Result<(), DavBackendError>> + Send {
        std::future::ready(Ok(()))
    }
}

impl DavWriteSystem for VersionedWrite {
    type Handle = RecordingWrite;
    type RangeHandle = DavNoRangeWrite;
    type Version = String;

    fn version<'a>(&'a self, metadata: &'a VersionedMeta) -> Option<&'a String> {
        self.provides_version.then_some(&metadata.version)
    }

    fn open_write<'a>(
        &'a self,
        _target: &'a memory::PathTarget,
        mode: DavWriteMode<'a, String>,
        _options: DavWriteOptions,
    ) -> impl Future<Output = Result<Self::Handle, DavWriteError>> + Send + 'a {
        if let DavWriteMode::ReplaceUnchanged(version) = mode
            && let Ok(mut seen) = self.seen.lock()
        {
            *seen = Some(version.clone());
        }
        std::future::ready(Ok(RecordingWrite))
    }
}

fn send_versioned(
    versioned: &VersionedWrite,
    path: &str,
    headers: &[(&str, &str)],
    body: Vec<Result<&'static [u8], DavBodyError>>,
) -> DavResponse {
    let origin = "https://dav.example"
        .parse::<DavRequestOrigin>()
        .expect("origin");
    let uri: http::Uri = format!("{PREFIX}{path}").parse().expect("request URI");
    let target = DavRequestHead::parse_target(&uri, PREFIX, &origin).expect("request target");
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        map.append(
            HeaderName::from_bytes(name.as_bytes()).expect("header name"),
            HeaderValue::from_str(value).expect("header value"),
        );
    }
    let head = DavRequestHead::parse_known_method(
        DavMethod::Put,
        &target,
        &map,
        aster_forge_webdav::wire::headers::DavPropfindDepthPolicy::AllowInfinity,
    )
    .expect("request head");
    let body = futures::stream::iter(body.into_iter().map(|chunk| chunk.map(Bytes::from_static)));
    let snapshot = snapshot(&[DavMethod::Options, DavMethod::Put]);
    block_on(async {
        let resolved = versioned
            .resolve(head.target())
            .await
            .expect("the versioned backend resolves every path");
        let request = DavRequestResource::bind(&head, resolved).expect("the request's own path");
        put(
            versioned,
            &versioned.inner,
            &request,
            alice(),
            &snapshot,
            body,
            PREFIX,
        )
        .await
    })
}

/// A precondition-bound write is bound to the backend's version token from
/// [`DavWriteSystem::version`], not to its metadata type: `ReplaceUnchanged` carries the version
/// value, which here is a string distinct from the entity tag the preconditions compared.
#[test]
fn replace_unchanged_binds_the_write_to_the_backends_version() {
    let versioned = VersionedWrite {
        inner: Memory::new(&[], &["/a.txt"]),
        provides_version: true,
        seen: Arc::new(Mutex::new(None)),
    };
    let response = send_versioned(
        &versioned,
        "/a.txt",
        &[("If-Match", "\"v1\"")],
        vec![Ok(b"new".as_slice())],
    );
    assert_eq!(response.status, StatusCode::NO_CONTENT);
    assert_eq!(
        versioned.seen.lock().unwrap().clone(),
        Some("snapshot:v1".to_owned())
    );
}

/// When the metadata cannot name a version, a precondition-bound write fails closed with 412 and
/// never opens the write port.
#[test]
fn a_write_without_a_backend_version_fails_closed_with_412() {
    let versioned = VersionedWrite {
        inner: Memory::new(&[], &["/a.txt"]),
        provides_version: false,
        seen: Arc::new(Mutex::new(None)),
    };
    let response = send_versioned(
        &versioned,
        "/a.txt",
        &[("If-Match", "\"v1\"")],
        vec![Ok(b"new".as_slice())],
    );
    assert_eq!(response.status, StatusCode::PRECONDITION_FAILED);
    assert_eq!(versioned.seen.lock().unwrap().clone(), None);
}
