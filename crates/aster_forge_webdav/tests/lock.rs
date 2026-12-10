//! LOCK and UNLOCK run in Forge ([RFC 4918 §9.10](https://www.rfc-editor.org/rfc/rfc4918#section-9.10),
//! [§9.11](https://www.rfc-editor.org/rfc/rfc4918#section-9.11)).
//!
//! Every test sends a request through [`lock`] or [`unlock`] to an in-memory backend that only
//! implements the ports, and checks the response and the port calls against the cited text.

use std::time::Duration;

use aster_forge_webdav::{
    methods::lock::{lock, unlock, write_error_response},
    path::DavPath,
    ports::backend::{
        DavBackendError, DavBackendErrorKind, DavLockError, DavLockRefusal, DavLockScope,
        DavRequestResource, DavResolve,
    },
    ports::credential::{DavPrincipal, DavPrincipalId},
    wire::headers::DavTreeDepth,
    wire::request::{DavMethod, DavRequestHead, DavRequestOrigin},
    wire::response::{DavResponse, DavResponseBody},
};
use futures::executor::block_on;
use http::StatusCode;
use http::header::{HeaderMap, HeaderName, HeaderValue};

#[path = "support/memory.rs"]
#[expect(
    dead_code,
    reason = "the shared backend's write and MKCOL helpers serve the PUT and MKCOL suites"
)]
mod memory;

use memory::{Call, Memory, held};

const PREFIX: &str = "/webdav";
const MAXIMUM: Duration = Duration::from_hours(1);
/// Forge asked the backend for nothing.
const NO_CALLS: [Call; 0] = [];

fn alice() -> DavPrincipal {
    DavPrincipal::Authenticated(DavPrincipalId::new("alice").expect("principal id"))
}

fn bob() -> DavPrincipal {
    DavPrincipal::Authenticated(DavPrincipalId::new("bob").expect("principal id"))
}

/// A `method` request to `path` with `headers`, parsed as a transport does.
fn head(method: DavMethod, path: &str, headers: &[(&str, &str)]) -> DavRequestHead {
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
    DavRequestHead::parse_known_method(method, &target, &map).expect("request head")
}

fn send_lock(
    memory: &Memory,
    principal: DavPrincipal,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> DavResponse {
    let head = head(DavMethod::Lock, path, headers);
    block_on(async {
        let target = memory
            .resolve(head.target())
            .await
            .expect("the memory backend resolves every path");
        let request = DavRequestResource::bind(&head, target).expect("the request's own path");
        lock(
            memory,
            memory,
            &request,
            principal,
            body.as_bytes(),
            MAXIMUM,
            PREFIX,
        )
        .await
    })
}

fn send_unlock(
    memory: &Memory,
    principal: DavPrincipal,
    path: &str,
    headers: &[(&str, &str)],
) -> DavResponse {
    let head = head(DavMethod::Unlock, path, headers);
    block_on(async {
        let target = memory
            .resolve(head.target())
            .await
            .expect("the memory backend resolves every path");
        let request = DavRequestResource::bind(&head, target).expect("the request's own path");
        unlock(memory, memory, &request, principal, PREFIX).await
    })
}

fn lockinfo(scope: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:{scope}/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
  <D:owner><D:href>http://example.org/~alice/</D:href></D:owner>
</D:lockinfo>"#
    )
}

fn body(response: &DavResponse) -> String {
    match &response.body {
        DavResponseBody::Bytes(bytes) => String::from_utf8(bytes.to_vec()).expect("UTF-8 body"),
        DavResponseBody::Empty => String::new(),
        DavResponseBody::Stream(_) | DavResponseBody::MultiStatus(_) => {
            panic!("LOCK and UNLOCK answer with a buffered body")
        }
    }
}

fn header<'a>(response: &'a DavResponse, name: &str) -> Option<&'a str> {
    response
        .headers
        .get(name)
        .map(|value| value.to_str().expect("ASCII header"))
}

/// "Responses to this method MUST NOT be cached" (§9.10, §9.11).
fn assert_not_cached(response: &DavResponse) {
    assert_eq!(header(response, "Cache-Control"), Some("no-store"));
}

/// RFC 4918 §9.10.1: a new lock on an existing resource answers with the lock in
/// `DAV:lockdiscovery`, which "MUST contain the full information about the lock just granted",
/// with the token in `Lock-Token`, and with the client's `owner` preserved. §9.10.6: 200.
#[test]
fn rfc4918_9_10_1_a_new_lock_answers_its_lockdiscovery_and_lock_token() {
    let memory = Memory::new(&[], &["/a.txt"]);
    let response = send_lock(&memory, alice(), "/a.txt", &[], &lockinfo("exclusive"));

    assert_eq!(response.status, StatusCode::OK);
    assert_not_cached(&response);
    assert_eq!(
        header(&response, "Content-Type"),
        Some("application/xml; charset=utf-8")
    );
    assert_eq!(header(&response, "Lock-Token"), Some("<urn:uuid:memory-1>"));
    let xml = body(&response);
    for expected in [
        "lockdiscovery",
        "activelock",
        "<D:exclusive/>",
        "<D:write/>",
        "http://example.org/~alice/",
        "urn:uuid:memory-1",
        "/webdav/a.txt",
    ] {
        assert!(xml.contains(expected), "{expected} missing from {xml}");
    }
    assert_eq!(memory.locks().len(), 1);
}

/// RFC 4918 §9.10.4 and §7.3: a lock on an unmapped URL creates an empty, non-collection
/// resource, and the response "MUST indicate that a resource was created, by use of the
/// '201 Created' response code".
#[test]
fn rfc4918_9_10_4_a_lock_on_an_unmapped_url_creates_the_resource_with_201() {
    let memory = Memory::new(&["/docs"], &[]);
    let response = send_lock(
        &memory,
        alice(),
        "/docs/new.txt",
        &[],
        &lockinfo("exclusive"),
    );

    assert_eq!(response.status, StatusCode::CREATED);
    assert_not_cached(&response);
    assert!(header(&response, "Lock-Token").is_some());
    assert!(memory.has_file("/docs/new.txt"));
}

/// RFC 4918 §9.10.6: "409 (Conflict) - A resource cannot be created at the destination until one
/// or more intermediate collections have been created."
#[test]
fn rfc4918_9_10_6_a_lock_below_a_missing_collection_is_409() {
    let memory = Memory::new(&[], &[]);
    let response = send_lock(
        &memory,
        alice(),
        "/missing/new.txt",
        &[],
        &lockinfo("exclusive"),
    );

    assert_eq!(response.status, StatusCode::CONFLICT);
    assert_not_cached(&response);
    assert!(!memory.has_file("/missing/new.txt"));
}

/// RFC 4918 §9.10.5 and §9.10.6: an exclusive lock is compatible with no other lock, so a second
/// lock fails with "423 (Locked), potentially with 'no-conflicting-lock' precondition code", which
/// names the root of the lock in its way (§16).
#[test]
fn rfc4918_9_10_5_a_conflicting_lock_is_423_with_no_conflicting_lock() {
    let memory = Memory::new(&["/docs"], &["/docs/a.txt"]);
    memory.hold(held(
        "urn:uuid:alice",
        "/docs/",
        "alice",
        DavLockScope::Exclusive,
        DavTreeDepth::Infinity,
    ));
    let response = send_lock(&memory, bob(), "/docs/a.txt", &[], &lockinfo("shared"));

    assert_eq!(response.status, StatusCode::LOCKED);
    assert_not_cached(&response);
    let xml = body(&response);
    assert!(xml.contains("no-conflicting-lock"), "{xml}");
    assert!(xml.contains("/webdav/docs/"), "{xml}");
    assert_eq!(memory.locks().len(), 1);
}

/// RFC 4918 §9.10.5: shared locks are compatible ("Shared Lock OK: True").
#[test]
fn rfc4918_9_10_5_shared_locks_coexist() {
    let memory = Memory::new(&[], &["/a.txt"]);
    let first = send_lock(&memory, alice(), "/a.txt", &[], &lockinfo("shared"));
    let second = send_lock(&memory, bob(), "/a.txt", &[], &lockinfo("shared"));

    assert_eq!(first.status, StatusCode::OK);
    assert_eq!(second.status, StatusCode::OK);
    assert_eq!(memory.locks().len(), 2);
}

/// RFC 4918 §9.10.3: "If no Depth header is submitted on a LOCK request, then the request MUST
/// act as if a 'Depth:infinity' had been submitted", 0 locks the resource alone, and "Values
/// other than 0 or infinity MUST NOT be used".
#[test]
fn rfc4918_9_10_3_lock_depth_is_zero_or_infinity_and_defaults_to_infinity() {
    for (headers, depth) in [
        (&[][..], DavTreeDepth::Infinity),
        (&[("Depth", "infinity")][..], DavTreeDepth::Infinity),
        (&[("Depth", "0")][..], DavTreeDepth::Zero),
    ] {
        let memory = Memory::new(&["/docs"], &[]);
        let response = send_lock(&memory, alice(), "/docs/", headers, &lockinfo("exclusive"));
        assert_eq!(response.status, StatusCode::OK, "{headers:?}");
        let expected = match depth {
            DavTreeDepth::Zero => "<D:depth>0</D:depth>",
            DavTreeDepth::Infinity => "<D:depth>infinity</D:depth>",
        };
        assert!(body(&response).contains(expected), "{headers:?}");
        assert!(
            matches!(memory.calls().as_slice(), [Call::Lock { depth: called, .. }] if *called == depth),
            "{headers:?}"
        );
    }

    for value in ["1", "two"] {
        let memory = Memory::new(&["/docs"], &[]);
        let response = send_lock(
            &memory,
            alice(),
            "/docs/",
            &[("Depth", value)],
            &lockinfo("exclusive"),
        );
        assert_eq!(response.status, StatusCode::BAD_REQUEST, "Depth: {value}");
        assert_eq!(memory.calls(), NO_CALLS, "Depth: {value}");
    }
}

/// RFC 4918 §10.7: the server "is not required to honor" `Timeout`, and picks among the client's
/// values. Forge takes the first value it understands, at most the product's maximum, and
/// `Infinite` or no header gets the maximum.
#[test]
fn rfc4918_10_7_the_timeout_is_negotiated_down_to_the_maximum() {
    for (value, granted) in [
        (None, MAXIMUM),
        (Some("Infinite"), MAXIMUM),
        (Some("Second-60"), Duration::from_mins(1)),
        (Some("Second-4100000000"), MAXIMUM),
        (Some("Second-18446744073709551615"), MAXIMUM),
        (Some("Extension, Second-60"), Duration::from_mins(1)),
        // RFC 2616 §2.1 (RFC 4918 §2): quoted literals are case-insensitive.
        (Some("second-60"), Duration::from_mins(1)),
        (Some("INFINITE"), MAXIMUM),
        (Some("Infinite, Second-60"), MAXIMUM),
    ] {
        let memory = Memory::new(&[], &["/a.txt"]);
        let headers = value
            .map(|value| ("Timeout", value))
            .into_iter()
            .collect::<Vec<_>>();
        let response = send_lock(&memory, alice(), "/a.txt", &headers, &lockinfo("exclusive"));
        assert_eq!(response.status, StatusCode::OK, "{value:?}");
        assert!(
            body(&response).contains(&format!("Second-{}", granted.as_secs())),
            "{value:?}"
        );
        assert!(
            matches!(memory.calls().as_slice(), [Call::Lock { timeout, .. }] if *timeout == granted),
            "{value:?}"
        );
    }

    // The RFC lets a server ignore a value it does not understand; Forge refuses it instead, so
    // a client never holds a lock for a lifetime it did not ask for.
    let memory = Memory::new(&[], &["/a.txt"]);
    let response = send_lock(
        &memory,
        alice(),
        "/a.txt",
        &[("Timeout", "Extension")],
        &lockinfo("exclusive"),
    );
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert_eq!(memory.calls(), NO_CALLS);
}

/// RFC 4918 §9.10.1 and §14.11: a new lock needs a `DAV:lockinfo` body. A body that is not one
/// is 400; an external entity is 403 with `DAV:no-external-entities` (§16, §20.6).
#[test]
fn rfc4918_14_11_a_lock_body_must_be_lockinfo() {
    for (body, status) in [
        ("<D:propfind xmlns:D=\"DAV:\"/>", StatusCode::BAD_REQUEST),
        ("not XML", StatusCode::BAD_REQUEST),
        (
            "<?xml version=\"1.0\"?><!DOCTYPE x [<!ENTITY e SYSTEM \"file:///etc/passwd\">]><D:lockinfo xmlns:D=\"DAV:\">&e;</D:lockinfo>",
            StatusCode::FORBIDDEN,
        ),
    ] {
        let memory = Memory::new(&[], &["/a.txt"]);
        let response = send_lock(&memory, alice(), "/a.txt", &[], body);
        assert_eq!(response.status, status, "{body}");
        assert_not_cached(&response);
        assert_eq!(memory.calls(), NO_CALLS, "{body}");
    }
}

/// RFC 4918 §6.4: "There is no requirement for servers to accept LOCK requests from all users or
/// from anonymous users." Forge refuses an anonymous LOCK with 403 before it reads the body, and
/// nobody could use a lock without a creator.
#[test]
fn rfc4918_6_4_an_anonymous_lock_is_refused_before_the_body_is_read() {
    for body in [lockinfo("exclusive"), "not XML".to_owned(), String::new()] {
        let memory = Memory::new(&[], &["/a.txt"]);
        let response = send_lock(&memory, DavPrincipal::Anonymous, "/a.txt", &[], &body);
        assert_eq!(response.status, StatusCode::FORBIDDEN, "{body}");
        assert_not_cached(&response);
        assert_eq!(memory.calls(), NO_CALLS);
    }
}

/// RFC 4918 §9.10.6 and §10.4.1: a LOCK evaluates its `If` header like any method, and one that
/// is false is 412 before the backend is asked for anything.
#[test]
fn rfc4918_10_4_1_a_false_if_header_is_412_before_the_lock() {
    let memory = Memory::new(&[], &["/a.txt"]);
    let response = send_lock(
        &memory,
        alice(),
        "/a.txt",
        &[("If", "([\"other-etag\"])")],
        &lockinfo("exclusive"),
    );
    assert_eq!(response.status, StatusCode::PRECONDITION_FAILED);
    assert_eq!(memory.calls(), NO_CALLS);
}

/// RFC 4918 §7.4: a lock on the parent protects "any request that would create a new resource in
/// a write locked collection", which a LOCK on an unmapped URL is (§7.3). Without the parent
/// lock's token the request is 423 with `DAV:lock-token-submitted` naming the parent lock's root,
/// and the backend is not asked; with it, the lock is created.
#[test]
fn rfc4918_7_4_a_lock_that_creates_a_member_needs_the_parent_locks_token() {
    let memory = Memory::new(&["/docs"], &[]);
    memory.hold(held(
        "urn:uuid:parent",
        "/docs/",
        "alice",
        DavLockScope::Exclusive,
        DavTreeDepth::Zero,
    ));

    let refused = send_lock(
        &memory,
        alice(),
        "/docs/new.txt",
        &[],
        &lockinfo("exclusive"),
    );
    assert_eq!(refused.status, StatusCode::LOCKED);
    assert_not_cached(&refused);
    let xml = body(&refused);
    assert!(xml.contains("lock-token-submitted"), "{xml}");
    assert!(xml.contains("/webdav/docs/"), "{xml}");
    assert_eq!(memory.calls(), NO_CALLS);

    let granted = send_lock(
        &memory,
        alice(),
        "/docs/new.txt",
        &[("If", "</webdav/docs/> (<urn:uuid:parent>)")],
        &lockinfo("exclusive"),
    );
    assert_eq!(granted.status, StatusCode::CREATED);
    assert!(memory.has_file("/docs/new.txt"));
}

/// RFC 4918 §9.10.2: a refresh "MUST NOT have a body", names its lock "using the 'If' header with
/// a single lock token", gets no `Lock-Token` header, and its body "MUST contain the new value for
/// the DAV:lockdiscovery property". "A server MUST ignore the Depth header on a LOCK refresh."
#[test]
fn rfc4918_9_10_2_a_refresh_renews_the_one_lock_its_if_header_names() {
    for depth in [None, Some("1"), Some("not a depth")] {
        let memory = Memory::new(&[], &["/a.txt"]);
        memory.hold(held(
            "urn:uuid:alice",
            "/a.txt",
            "alice",
            DavLockScope::Exclusive,
            DavTreeDepth::Zero,
        ));
        let mut headers = vec![("If", "(<urn:uuid:alice>)"), ("Timeout", "Second-120")];
        headers.extend(depth.map(|depth| ("Depth", depth)));
        let response = send_lock(&memory, alice(), "/a.txt", &headers, "");

        assert_eq!(response.status, StatusCode::OK, "Depth: {depth:?}");
        assert_not_cached(&response);
        assert!(header(&response, "Lock-Token").is_none());
        let xml = body(&response);
        assert!(xml.contains("lockdiscovery"), "{xml}");
        assert!(xml.contains("Second-120"), "{xml}");
        assert_eq!(
            memory.calls(),
            [Call::Refresh {
                token: "urn:uuid:alice".to_owned(),
                timeout: Duration::from_mins(2),
            }]
        );
    }
}

/// RFC 4918 §9.10.2: a refresh names "a single lock token (only one lock may be refreshed at a
/// time)". None, or two, is 400.
#[test]
fn rfc4918_9_10_2_a_refresh_needs_exactly_one_lock_token() {
    let memory = Memory::new(&[], &["/a.txt"]);
    for lock in [
        held(
            "urn:uuid:one",
            "/a.txt",
            "alice",
            DavLockScope::Shared,
            DavTreeDepth::Zero,
        ),
        held(
            "urn:uuid:two",
            "/a.txt",
            "alice",
            DavLockScope::Shared,
            DavTreeDepth::Zero,
        ),
    ] {
        memory.hold(lock);
    }
    for headers in [
        &[][..],
        &[("If", "([\"v1\"])")][..],
        &[("If", "(<urn:uuid:one>) (<urn:uuid:two>)")][..],
    ] {
        let response = send_lock(&memory, alice(), "/a.txt", headers, "");
        assert_eq!(response.status, StatusCode::BAD_REQUEST, "{headers:?}");
    }
    assert_eq!(memory.calls(), NO_CALLS);
}

/// RFC 4918 §9.10.6: a refresh whose "Request-URI did not fall within the scope of the lock
/// identified by the token" is "412 (Precondition Failed), with 'lock-token-matches-request-uri'".
/// The `If` header names the lock's own resource, so it holds, and the scope decides.
#[test]
fn rfc4918_9_10_6_a_refresh_outside_the_locks_scope_is_412() {
    let memory = Memory::new(&[], &["/a.txt", "/b.txt"]);
    memory.hold(held(
        "urn:uuid:alice",
        "/a.txt",
        "alice",
        DavLockScope::Exclusive,
        DavTreeDepth::Zero,
    ));
    let response = send_lock(
        &memory,
        alice(),
        "/b.txt",
        &[("If", "</webdav/a.txt> (<urn:uuid:alice>)")],
        "",
    );

    assert_eq!(response.status, StatusCode::PRECONDITION_FAILED);
    assert_not_cached(&response);
    assert!(body(&response).contains("lock-token-matches-request-uri"));
    assert_eq!(memory.calls(), NO_CALLS);
}

/// RFC 4918 §9.10.6: a refresh whose lock "could have disappeared, or the token may be invalid" is
/// 412 with `lock-token-matches-request-uri`. With the usual untagged `If: (<token>)`, the `If`
/// header itself is already false then; the 412 still names the condition. A false `If` for
/// another reason, with the lock in place, stays a plain 412.
#[test]
fn rfc4918_9_10_6_an_untagged_refresh_of_a_gone_lock_names_the_condition() {
    let memory = Memory::new(&[], &["/a.txt"]);
    let mut expired = held(
        "urn:uuid:expired",
        "/a.txt",
        "alice",
        DavLockScope::Exclusive,
        DavTreeDepth::Zero,
    );
    expired.timeout_at = Some(memory::NOW);
    memory.hold(expired);
    for token in ["urn:uuid:expired", "urn:uuid:unknown"] {
        let if_header = format!("(<{token}>)");
        let response = send_lock(&memory, alice(), "/a.txt", &[("If", &if_header)], "");
        assert_eq!(response.status, StatusCode::PRECONDITION_FAILED, "{token}");
        assert_not_cached(&response);
        assert!(
            body(&response).contains("lock-token-matches-request-uri"),
            "{token}"
        );
    }

    memory.hold(held(
        "urn:uuid:alice",
        "/a.txt",
        "alice",
        DavLockScope::Shared,
        DavTreeDepth::Zero,
    ));
    let response = send_lock(
        &memory,
        alice(),
        "/a.txt",
        &[("If", "(<urn:uuid:alice> [\"other-etag\"])")],
        "",
    );
    assert_eq!(response.status, StatusCode::PRECONDITION_FAILED);
    assert!(!body(&response).contains("lock-token-matches-request-uri"));
    assert_eq!(memory.calls(), NO_CALLS);
}

/// RFC 4918 §9.10.3: "If the lock cannot be granted to all resources, the server MUST return a
/// Multi-Status response with a 'response' element for at least one resource that prevented the
/// lock", and "SHOULD include a 'response' element for the Request-URI as well, with a 'status'
/// element containing 424 Failed Dependency". Forge follows this over §7.4's plain 423 (see
/// `methods::lock::lock`); a lock on the Request-URI or above it stays a 423.
#[test]
fn rfc4918_9_10_3_a_member_lock_refuses_a_depth_infinity_lock_with_207() {
    let memory = Memory::new(&["/docs"], &["/docs/a.txt"]);
    memory.hold(held(
        "urn:uuid:bob",
        "/docs/a.txt",
        "bob",
        DavLockScope::Exclusive,
        DavTreeDepth::Zero,
    ));
    let response = send_lock(&memory, alice(), "/docs/", &[], &lockinfo("exclusive"));

    assert_eq!(response.status, StatusCode::MULTI_STATUS);
    assert_not_cached(&response);
    let xml = body(&response);
    let member = xml
        .find("<D:href>/webdav/docs/a.txt</D:href>")
        .expect("the member's response");
    let request_uri = xml
        .find("<D:href>/webdav/docs/</D:href>")
        .expect("the Request-URI's response");
    assert!(xml[member..request_uri].contains("423"), "{xml}");
    assert!(
        xml[member..request_uri].contains("no-conflicting-lock"),
        "{xml}"
    );
    assert!(xml[request_uri..].contains("424"), "{xml}");
    assert_eq!(memory.locks().len(), 1);
}

/// The port's own failure, in its transaction, is answered by its kind.
#[test]
fn a_failure_of_the_lock_port_is_answered_by_its_kind() {
    for (error, status) in [
        (
            DavLockError::Backend(DavBackendError::new(DavBackendErrorKind::Internal)),
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
        (
            DavBackendError::new(DavBackendErrorKind::Forbidden).into(),
            StatusCode::FORBIDDEN,
        ),
        (DavLockError::ParentMissing, StatusCode::CONFLICT),
    ] {
        let mut memory = Memory::new(&[], &["/a.txt"]);
        memory.lock_failure = Some(error.clone());
        let response = send_lock(&memory, alice(), "/a.txt", &[], &lockinfo("exclusive"));
        assert_eq!(response.status, status, "{error:?}");
        assert_eq!(memory.calls().len(), 1, "{error:?}");
    }
    // One representation of a refusal.
    assert_eq!(
        DavLockError::from(DavBackendError::new(DavBackendErrorKind::Forbidden)),
        DavLockError::Forbidden
    );
}

/// RFC 4918 §6.4: only the creator may use a lock, so another principal that submits its token
/// cannot refresh it: 403.
#[test]
fn rfc4918_6_4_only_the_creator_refreshes_a_lock() {
    let memory = Memory::new(&[], &["/a.txt"]);
    memory.hold(held(
        "urn:uuid:alice",
        "/a.txt",
        "alice",
        DavLockScope::Exclusive,
        DavTreeDepth::Zero,
    ));
    let response = send_lock(
        &memory,
        bob(),
        "/a.txt",
        &[("If", "(<urn:uuid:alice>)")],
        "",
    );

    assert_eq!(response.status, StatusCode::FORBIDDEN);
    assert_eq!(memory.calls(), NO_CALLS);
}

/// RFC 4918 §11.5: 507 when "the server is unable to store the representation needed to
/// successfully complete the request"; Forge answers a backend's lock limit with it.
#[test]
fn rfc4918_11_5_a_full_lock_store_is_507() {
    let mut memory = Memory::new(&[], &["/a.txt"]);
    memory.lock_limit = 0;
    let response = send_lock(&memory, alice(), "/a.txt", &[], &lockinfo("exclusive"));

    assert_eq!(response.status, StatusCode::INSUFFICIENT_STORAGE);
    assert_not_cached(&response);
}

/// A backend failure is answered by its kind, the same way for LOCK and UNLOCK.
#[test]
fn a_backend_failure_is_answered_by_its_kind() {
    for (kind, status) in [
        (DavBackendErrorKind::Forbidden, StatusCode::FORBIDDEN),
        (
            DavBackendErrorKind::Internal,
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
    ] {
        let mut memory = Memory::new(&[], &["/a.txt"]);
        memory.hold(held(
            "urn:uuid:alice",
            "/a.txt",
            "alice",
            DavLockScope::Exclusive,
            DavTreeDepth::Zero,
        ));
        memory.failure = Some(kind);
        let locked = send_lock(&memory, alice(), "/a.txt", &[], &lockinfo("exclusive"));
        assert_eq!(locked.status, status, "LOCK {kind:?}");
        assert_not_cached(&locked);
        let unlocked = send_unlock(
            &memory,
            alice(),
            "/a.txt",
            &[("Lock-Token", "<urn:uuid:alice>")],
        );
        assert_eq!(unlocked.status, status, "UNLOCK {kind:?}");
        assert_not_cached(&unlocked);
    }
}

/// RFC 4918 §9.11 and §9.11.1: UNLOCK removes the lock named by `Lock-Token` and answers 204
/// "rather than 200 OK, since 200 OK would imply a response body".
#[test]
fn rfc4918_9_11_unlock_removes_the_lock_with_204() {
    let memory = Memory::new(&[], &["/a.txt"]);
    memory.hold(held(
        "urn:uuid:alice",
        "/a.txt",
        "alice",
        DavLockScope::Exclusive,
        DavTreeDepth::Zero,
    ));
    let response = send_unlock(
        &memory,
        alice(),
        "/a.txt",
        &[("Lock-Token", "<urn:uuid:alice>")],
    );

    assert_eq!(response.status, StatusCode::NO_CONTENT);
    assert_not_cached(&response);
    assert_eq!(memory.locks().len(), 0);
}

/// RFC 4918 §9.11.1: "400 (Bad Request) - No lock token was provided." A value that is not a
/// Coded-URL (§10.5) is no lock token either.
#[test]
fn rfc4918_9_11_1_unlock_without_a_lock_token_is_400() {
    for headers in [
        &[][..],
        &[("Lock-Token", "urn:uuid:alice")][..],
        &[("Lock-Token", "<>")][..],
        &[("Lock-Token", "<<urn:uuid:alice>>")][..],
        &[("Lock-Token", "<one><two>")][..],
    ] {
        let memory = Memory::new(&[], &["/a.txt"]);
        let response = send_unlock(&memory, alice(), "/a.txt", headers);
        assert_eq!(response.status, StatusCode::BAD_REQUEST, "{headers:?}");
        assert_eq!(memory.calls(), NO_CALLS);
    }
}

/// RFC 4918 §9.11.1: "409 (Conflict), with 'lock-token-matches-request-uri' precondition - The
/// resource was not locked, or the request was made to a Request-URI that was not within the
/// scope of the lock."
#[test]
fn rfc4918_9_11_1_unlock_outside_the_locks_scope_is_409() {
    let memory = Memory::new(&[], &["/a.txt", "/b.txt"]);
    memory.hold(held(
        "urn:uuid:alice",
        "/a.txt",
        "alice",
        DavLockScope::Exclusive,
        DavTreeDepth::Zero,
    ));
    for (path, token) in [
        ("/b.txt", "<urn:uuid:alice>"),
        ("/a.txt", "<urn:uuid:unknown>"),
    ] {
        let response = send_unlock(&memory, alice(), path, &[("Lock-Token", token)]);
        assert_eq!(response.status, StatusCode::CONFLICT, "{path} {token}");
        assert_not_cached(&response);
        assert!(body(&response).contains("lock-token-matches-request-uri"));
    }
    assert_eq!(memory.locks().len(), 1);
    assert_eq!(memory.calls(), NO_CALLS);
}

/// RFC 4918 §9.11.1: "403 (Forbidden) - The currently authenticated principal does not have
/// permission to remove the lock." §6.4: a server "MAY allow privileged users other than the lock
/// creator to destroy a lock", which the backend decides; a lock without a creator ends by
/// timeout only.
#[test]
fn rfc4918_6_4_only_the_creator_or_a_privileged_principal_unlocks() {
    let mut memory = Memory::new(&[], &["/a.txt", "/b.txt"]);
    memory.lock_administrators = vec!["carol".to_owned()];
    memory.hold(held(
        "urn:uuid:alice",
        "/a.txt",
        "alice",
        DavLockScope::Exclusive,
        DavTreeDepth::Zero,
    ));
    memory.hold(held(
        "urn:uuid:nobody",
        "/b.txt",
        "",
        DavLockScope::Exclusive,
        DavTreeDepth::Zero,
    ));
    let carol = DavPrincipal::Authenticated(DavPrincipalId::new("carol").expect("carol"));

    let refused = send_unlock(
        &memory,
        bob(),
        "/a.txt",
        &[("Lock-Token", "<urn:uuid:alice>")],
    );
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    let product_lock = send_unlock(
        &memory,
        carol.clone(),
        "/b.txt",
        &[("Lock-Token", "<urn:uuid:nobody>")],
    );
    assert_eq!(product_lock.status, StatusCode::FORBIDDEN);
    assert_eq!(memory.locks().len(), 2);

    let privileged = send_unlock(
        &memory,
        carol,
        "/a.txt",
        &[("Lock-Token", "<urn:uuid:alice>")],
    );
    assert_eq!(privileged.status, StatusCode::NO_CONTENT);
    assert_eq!(memory.locks().len(), 1);
}

/// RFC 4918 §9.11: "when the If header is present, it has its normal meaning as a conditional
/// header": a false one is 412, and the lock stays.
#[test]
fn rfc4918_9_11_unlock_evaluates_its_if_header() {
    let memory = Memory::new(&[], &["/a.txt"]);
    memory.hold(held(
        "urn:uuid:alice",
        "/a.txt",
        "alice",
        DavLockScope::Exclusive,
        DavTreeDepth::Zero,
    ));
    let response = send_unlock(
        &memory,
        alice(),
        "/a.txt",
        &[("Lock-Token", "<urn:uuid:alice>"), ("If", "([\"other\"])")],
    );
    assert_eq!(response.status, StatusCode::PRECONDITION_FAILED);
    assert_eq!(memory.locks().len(), 1);
}

/// RFC 4918 §16: a refused write names the lock root in `DAV:lock-token-submitted`, unless the
/// request already submitted that token, when asking for it again would mislead the client.
#[test]
fn rfc4918_16_a_refused_write_names_the_lock_root_unless_the_token_was_submitted() {
    let path = DavPath::new("/folder/a b.txt").expect("path");
    let conflict = write_error_response(
        PREFIX,
        &DavLockRefusal::TokenNotSubmitted {
            lock_root: path.clone(),
            checked: path.clone(),
        }
        .into(),
    );
    assert_eq!(conflict.status, StatusCode::LOCKED);
    assert_not_cached(&conflict);
    let xml = body(&conflict);
    assert!(xml.contains("lock-token-submitted"), "{xml}");
    assert!(xml.contains("/webdav/folder/a%20b.txt"), "{xml}");

    let unusable = write_error_response(
        PREFIX,
        &DavLockRefusal::NotUsable {
            lock_root: path.clone(),
            checked: path,
        }
        .into(),
    );
    assert_eq!(unusable.status, StatusCode::LOCKED);
    assert_not_cached(&unusable);
    assert!(matches!(unusable.body, DavResponseBody::Empty));

    let failed = write_error_response(
        PREFIX,
        &DavBackendError::new(DavBackendErrorKind::QuotaExceeded).into(),
    );
    assert_eq!(failed.status, StatusCode::INSUFFICIENT_STORAGE);
}

/// The LOCK response's remaining time is measured from a clock read before the lock commits: a
/// clock that fails once the lock exists cannot turn a granted lock into a 500 without its token,
/// and a clock that fails before leaves no lock.
#[test]
fn a_clock_failure_never_follows_a_committed_lock() {
    for create in [true, false] {
        let fresh = |clock_failure| {
            let mut memory = Memory::new(&[], &["/a.txt"]);
            memory.clock_failure = Some(clock_failure);
            if !create {
                memory.hold(held(
                    "urn:uuid:alice",
                    "/a.txt",
                    "alice",
                    DavLockScope::Exclusive,
                    DavTreeDepth::Zero,
                ));
            }
            memory
        };
        let send = |memory: &Memory| {
            if create {
                send_lock(memory, alice(), "/a.txt", &[], &lockinfo("exclusive"))
            } else {
                send_lock(
                    memory,
                    alice(),
                    "/a.txt",
                    &[("If", "(<urn:uuid:alice>)"), ("Timeout", "Second-120")],
                    "",
                )
            }
        };

        let after_commit = fresh(memory::ClockFailure::AfterCommit);
        let response = send(&after_commit);
        assert_eq!(response.status, StatusCode::OK, "create: {create}");
        assert!(body(&response).contains("Second-"), "create: {create}");

        let broken = fresh(memory::ClockFailure::Always);
        let response = send(&broken);
        assert_eq!(
            response.status,
            StatusCode::INTERNAL_SERVER_ERROR,
            "create: {create}"
        );
        assert_eq!(
            broken.locks().len(),
            usize::from(!create),
            "create: {create}"
        );
        assert!(
            broken
                .calls()
                .iter()
                .all(|call| !matches!(call, Call::Lock { .. } | Call::Refresh { .. })),
            "create: {create}"
        );
    }
}

/// RFC 4918 §6.1 and §7.4: a lock covers its root, and a depth-infinity lock every descendant.
#[test]
fn rfc4918_7_4_lock_coverage_follows_depth_on_segment_boundaries() {
    for (root, depth, path, covered) in [
        ("/a/", DavTreeDepth::Zero, "/a/", true),
        ("/a/", DavTreeDepth::Zero, "/a", true),
        ("/a.txt", DavTreeDepth::Zero, "/a.txt", true),
        ("/a/", DavTreeDepth::Zero, "/a/b", false),
        ("/a/", DavTreeDepth::Infinity, "/a/b", true),
        ("/a/", DavTreeDepth::Infinity, "/a/b/c/", true),
        // A collection lock stored without its slash covers the same members.
        ("/a", DavTreeDepth::Infinity, "/a/b", true),
        // A name prefix is not an ancestor, and a lock never covers its parent.
        ("/a", DavTreeDepth::Infinity, "/ab", false),
        ("/a/", DavTreeDepth::Infinity, "/ab/c", false),
        ("/a/b", DavTreeDepth::Infinity, "/a/", false),
        ("/", DavTreeDepth::Zero, "/", true),
        ("/", DavTreeDepth::Zero, "/a", false),
        ("/", DavTreeDepth::Infinity, "/a/b", true),
    ] {
        let lock = held(
            "urn:uuid:covers",
            root,
            "alice",
            DavLockScope::Exclusive,
            depth,
        );
        assert_eq!(
            lock.covers(&DavPath::new(path).expect("path")),
            covered,
            "lock on {root}, {depth:?}, against {path}"
        );
    }
}

/// RFC 9110 §13.2.1: a LOCK that creates a resource under a locked parent is 423 even when its
/// `If` header is false; the refusal is detectable before the method acts.
#[test]
fn rfc9110_13_2_1_a_parent_lock_precedes_the_if_header() {
    let memory = Memory::new(&["/docs"], &[]);
    memory.hold(held(
        "urn:uuid:bob",
        "/docs/",
        "bob",
        DavLockScope::Exclusive,
        DavTreeDepth::Zero,
    ));
    let response = send_lock(
        &memory,
        alice(),
        "/docs/new.txt",
        &[("If", "([\"other\"])")],
        &lockinfo("exclusive"),
    );
    assert_eq!(response.status, StatusCode::LOCKED);
    assert_eq!(memory.calls(), NO_CALLS);
}

/// [RFC 4918 §11.5](https://www.rfc-editor.org/rfc/rfc4918#section-11.5): a lock port refusing on
/// a server limit that is neither quota nor disk (a lock-metadata budget) answers LOCK and UNLOCK
/// with a plain 507 and no precondition body.
#[test]
fn rfc4918_11_5_a_lock_over_a_storage_limit_is_a_plain_507() {
    let mut memory = Memory::new(&[], &["/a.txt"]);
    memory.hold(held(
        "urn:uuid:alice",
        "/a.txt",
        "alice",
        DavLockScope::Exclusive,
        DavTreeDepth::Zero,
    ));
    memory.failure = Some(DavBackendErrorKind::StorageLimit);
    let locked = send_lock(&memory, alice(), "/a.txt", &[], &lockinfo("exclusive"));
    assert_eq!(locked.status, StatusCode::INSUFFICIENT_STORAGE);
    assert!(
        matches!(locked.body, DavResponseBody::Empty),
        "{}",
        body(&locked)
    );
    let unlocked = send_unlock(
        &memory,
        alice(),
        "/a.txt",
        &[("Lock-Token", "<urn:uuid:alice>")],
    );
    assert_eq!(unlocked.status, StatusCode::INSUFFICIENT_STORAGE);
    assert!(matches!(unlocked.body, DavResponseBody::Empty));
}
