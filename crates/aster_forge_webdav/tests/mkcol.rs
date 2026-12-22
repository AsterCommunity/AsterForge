//! MKCOL runs in Forge ([RFC 4918 §9.3](https://www.rfc-editor.org/rfc/rfc4918#section-9.3)).
//!
//! Every test sends a request through [`mkcol`] to an in-memory backend that only implements the
//! ports, and checks the response and the port calls against the cited text.

use aster_forge_webdav::{
    discovery::capability::{DavCapabilityDeclaration, DavResourceState, plan_capabilities},
    methods::resource::mkcol,
    ports::backend::{
        DavBackendError, DavBackendErrorKind, DavLockScope, DavRequestResource, DavResolve,
        DavWriteError,
    },
    ports::credential::{DavPrincipal, DavPrincipalId},
    wire::headers::DavTreeDepth,
    wire::request::{DavBodyPolicy, DavMethod, DavMethodSet, DavRequestHead, DavRequestOrigin},
    wire::response::{DavBodyError, DavResponse, DavResponseBody, body_error_response},
};
use futures::executor::block_on;
use http::StatusCode;
use http::header::{HeaderMap, HeaderName, HeaderValue};

#[path = "support/profile.rs"]
mod profile;
use profile::Unlimited;

#[path = "support/memory.rs"]
#[expect(
    dead_code,
    reason = "the shared backend's lock and write helpers serve the other suites"
)]
mod memory;

use memory::{Call, Memory, held};

const PREFIX: &str = "/webdav";
const NO_CALLS: [Call; 0] = [];

fn send(memory: &Memory, path: &str, headers: &[(&str, &str)]) -> DavResponse {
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
        DavMethod::Mkcol,
        &target,
        &map,
        aster_forge_webdav::wire::headers::DavPropfindDepthPolicy::AllowInfinity,
    )
    .expect("request head");
    let alice = DavPrincipal::Authenticated(DavPrincipalId::new("alice").expect("principal id"));
    block_on(async {
        let resolved = memory
            .resolve(head.target())
            .await
            .expect("the memory backend resolves every path");
        let request = DavRequestResource::bind(&head, resolved).expect("the request's own path");
        mkcol(memory, memory, &request, alice, PREFIX).await
    })
}

fn not_cached(response: &DavResponse) -> bool {
    response
        .headers
        .get("Cache-Control")
        .is_some_and(|value| value == "no-store")
}

/// RFC 4918 §9.3: "MKCOL creates a new collection resource at the location specified by the
/// Request-URI", answered with 201 (§9.3.1); the response names it in `Content-Location`, and
/// "Responses to this method MUST NOT be cached".
#[test]
fn rfc4918_9_3_mkcol_creates_the_collection_with_201() {
    let memory = Memory::new(&["/docs"], &[]);
    let response = send(&memory, "/docs/new/", &[]);
    assert_eq!(response.status, StatusCode::CREATED);
    assert!(not_cached(&response));
    assert_eq!(
        response.headers.get("Content-Location").expect("location"),
        "/webdav/docs/new/"
    );
    assert!(memory.has_collection("/docs/new/"));
    assert_eq!(
        memory.calls(),
        [Call::CreateDir {
            path: "/docs/new/".to_owned()
        }]
    );
}

/// RFC 4918 §9.3: "If the Request-URI is already mapped to a resource, then the MKCOL MUST fail",
/// with "405 (Method Not Allowed) - MKCOL can only be executed on an unmapped URL" (§9.3.1). The
/// mount root is always mapped.
#[test]
fn rfc4918_9_3_1_mkcol_on_a_mapped_url_is_405() {
    let memory = Memory::new(&["/docs"], &["/a.txt"]);
    for path in ["/docs/", "/docs", "/a.txt", "/"] {
        let response = send(&memory, path, &[]);
        assert_eq!(response.status, StatusCode::METHOD_NOT_ALLOWED, "{path}");
        assert!(not_cached(&response), "{path}");
    }
    assert_eq!(memory.calls(), NO_CALLS);
}

/// RFC 4918 §9.3: "all ancestors MUST already exist, or the method MUST fail with a 409
/// (Conflict) status code", and the server "MUST NOT create those intermediate collections". A
/// parent that is a file is no collection. RFC 9110 §13.2.1: the 409 comes before preconditions.
#[test]
fn rfc4918_9_3_mkcol_without_a_parent_collection_is_409() {
    let memory = Memory::new(&[], &["/a.txt"]);
    for (path, headers) in [
        ("/missing/new/", &[][..]),
        ("/a.txt/new/", &[][..]),
        ("/missing/new/", &[("If", "([\"other\"])")][..]),
    ] {
        let response = send(&memory, path, headers);
        assert_eq!(response.status, StatusCode::CONFLICT, "{path} {headers:?}");
    }
    assert!(!memory.has_collection("/missing/"));
    assert_eq!(memory.calls(), NO_CALLS);
}

/// RFC 4918 §10.4: MKCOL evaluates its `If` header; a false one is 412.
#[test]
fn rfc4918_10_4_a_false_if_header_is_412() {
    let memory = Memory::new(&["/docs"], &[]);
    let response = send(&memory, "/docs/new/", &[("If", "(<urn:uuid:none>)")]);
    assert_eq!(response.status, StatusCode::PRECONDITION_FAILED);
    assert_eq!(memory.calls(), NO_CALLS);
}

/// RFC 4918 §7.4: a lock on the parent protects "any request that would create a new resource in
/// a write locked collection". Without its token, 423 naming the lock root; with it, 201.
#[test]
fn rfc4918_7_4_mkcol_needs_the_token_of_the_parents_lock() {
    let memory = Memory::new(&["/docs"], &[]);
    memory.hold(held(
        "urn:uuid:parent",
        "/docs/",
        "alice",
        DavLockScope::Exclusive,
        DavTreeDepth::Zero,
    ));
    let refused = send(&memory, "/docs/new/", &[]);
    assert_eq!(refused.status, StatusCode::LOCKED);
    let DavResponseBody::Bytes(xml) = &refused.body else {
        panic!("a DAV:error body");
    };
    let xml = String::from_utf8(xml.to_vec()).expect("UTF-8");
    assert!(xml.contains("lock-token-submitted"), "{xml}");
    assert!(xml.contains("/webdav/docs/"), "{xml}");
    assert_eq!(memory.calls(), NO_CALLS);

    let created = send(
        &memory,
        "/docs/new/",
        &[("If", "</webdav/docs/> (<urn:uuid:parent>)")],
    );
    assert_eq!(created.status, StatusCode::CREATED);
}

/// RFC 4918 §9.3.1: what the backend finds in its transaction keeps the statuses of the checks
/// before it: a resource that appeared meanwhile is 405, a parent that went away 409, and a full
/// store "507 (Insufficient Storage)".
#[test]
fn rfc4918_9_3_1_the_backends_refusal_keeps_the_mkcol_statuses() {
    for (failure, status) in [
        (
            DavBackendError::new(DavBackendErrorKind::AlreadyExists).into(),
            StatusCode::METHOD_NOT_ALLOWED,
        ),
        (
            DavBackendError::new(DavBackendErrorKind::NotFound).into(),
            StatusCode::CONFLICT,
        ),
        (
            DavBackendError::new(DavBackendErrorKind::QuotaExceeded).into(),
            StatusCode::INSUFFICIENT_STORAGE,
        ),
        (
            DavWriteError::PreconditionFailed,
            StatusCode::PRECONDITION_FAILED,
        ),
    ] {
        let mut memory = Memory::new(&["/docs"], &[]);
        memory.create_failure = Some(failure.clone());
        let response = send(&memory, "/docs/new/", &[]);
        assert_eq!(response.status, status, "{failure:?}");
        assert!(not_cached(&response), "{failure:?}");
    }
}

/// RFC 4918 §9.3: "If the server receives a MKCOL request entity type it does not support or
/// understand, it MUST respond with a 415 (Unsupported Media Type)". Forge defines no MKCOL body,
/// so the body policy is empty and the transport answers any body with 415 before MKCOL runs.
#[test]
fn rfc4918_9_3_a_mkcol_body_is_415() {
    let snapshot = plan_capabilities::<Unlimited>(DavCapabilityDeclaration::new(
        DavResourceState::Unmapped,
        DavMethodSet::from_methods(&[DavMethod::Options, DavMethod::Mkcol]),
    ))
    .expect("capability snapshot");
    assert_eq!(
        snapshot.body_policy(DavMethod::Mkcol, 1024),
        Ok(Some(DavBodyPolicy::Empty))
    );
    assert_eq!(
        body_error_response(DavBodyError::BodyNotAllowed).status,
        StatusCode::UNSUPPORTED_MEDIA_TYPE
    );
}

/// RFC 9110 §13.1.1: "An origin server MUST NOT perform the requested method if a received
/// If-Match condition evaluates to false". A MKCOL target is unmapped, so any `If-Match` is false
/// there: 412, nothing created. `If-None-Match: *` holds and the collection is created.
#[test]
fn rfc9110_13_1_1_mkcol_with_if_match_is_412() {
    for value in ["*", "\"v1\""] {
        let memory = Memory::new(&["/docs"], &[]);
        let response = send(&memory, "/docs/new/", &[("If-Match", value)]);
        assert_eq!(response.status, StatusCode::PRECONDITION_FAILED, "{value}");
        assert!(not_cached(&response), "{value}");
        assert!(!memory.has_collection("/docs/new/"), "{value}");
        assert_eq!(memory.calls(), NO_CALLS, "{value}");
    }
    let memory = Memory::new(&["/docs"], &[]);
    let response = send(&memory, "/docs/new/", &[("If-None-Match", "*")]);
    assert_eq!(response.status, StatusCode::CREATED);
}

/// RFC 9110 §13.2.1: the parent's lock refusal (423) precedes the preconditions' 412.
#[test]
fn rfc9110_13_2_1_mkcol_lock_refusal_precedes_the_preconditions() {
    let memory = Memory::new(&["/docs"], &[]);
    memory.hold(held(
        "urn:uuid:bob",
        "/docs/",
        "bob",
        DavLockScope::Exclusive,
        DavTreeDepth::Zero,
    ));
    for headers in [&[("If-Match", "*")][..], &[("If", "(<urn:uuid:none>)")][..]] {
        let response = send(&memory, "/docs/new/", headers);
        assert_eq!(response.status, StatusCode::LOCKED, "{headers:?}");
    }
}

/// [RFC 4331 §6](https://www.rfc-editor.org/rfc/rfc4331#section-6) names MKCOL among the requests
/// that answer an exceeded quota with 507 and `DAV:quota-not-exceeded`.
#[test]
fn rfc4331_6_a_mkcol_over_quota_is_507_with_quota_not_exceeded() {
    let mut memory = Memory::new(&["/docs"], &[]);
    memory.create_failure = Some(DavBackendError::new(DavBackendErrorKind::QuotaExceeded).into());
    let response = send(&memory, "/docs/new/", &[]);
    assert_eq!(response.status, StatusCode::INSUFFICIENT_STORAGE);
    let DavResponseBody::Bytes(xml) = &response.body else {
        panic!("a 507 with a precondition carries its XML body");
    };
    let xml = String::from_utf8(xml.to_vec()).expect("UTF-8");
    assert!(xml.contains("<D:quota-not-exceeded/>"), "{xml}");
    assert!(!memory.has_collection("/docs/new"));
}

/// [RFC 4918 §11.5](https://www.rfc-editor.org/rfc/rfc4918#section-11.5): a MKCOL refused by a
/// server limit that is neither quota nor disk is a plain 507, with no precondition body.
#[test]
fn rfc4918_11_5_a_mkcol_over_a_storage_limit_is_a_plain_507() {
    let mut memory = Memory::new(&["/docs"], &[]);
    memory.create_failure = Some(DavBackendError::new(DavBackendErrorKind::StorageLimit).into());
    let response = send(&memory, "/docs/new/", &[]);
    assert_eq!(response.status, StatusCode::INSUFFICIENT_STORAGE);
    assert!(matches!(response.body, DavResponseBody::Empty));
    assert!(!memory.has_collection("/docs/new"));
}
