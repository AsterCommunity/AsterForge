//! Contract tests for repeated DAV method headers.
//!
//! RFC 9110 §5.3 lets a sender repeat a field line only for a comma-separated list field.
//! `Depth`, `Overwrite`, `Destination`, `If` and `Lock-Token` are not lists, so a repeated line is
//! 400; `Timeout` is a list (`1#TimeType`, RFC 4918 §10.7), so its lines combine in received
//! order.

#![expect(
    clippy::indexing_slicing,
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use std::time::Duration;

use aster_forge_webdav::{
    methods::lock::{lock, unlock},
    ports::backend::{DavRequestResource, DavResolve},
    ports::credential::{DavPrincipal, DavPrincipalId},
    wire::headers::{
        DavOverwrite, DavPropfindDepthPolicy, DavProtocolError, DavProtocolErrorKind, Depth,
        destination_relative_path, parse_copy_depth, parse_delete_depth, parse_if_header,
        parse_move_depth, parse_overwrite, parse_propfind_depth,
    },
    wire::request::{DavMethod, DavRequestHead, DavRequestOrigin},
    wire::response::{DavResponse, DavResponseBody},
};
use futures::executor::block_on;
use http::header::{HeaderMap, HeaderName, HeaderValue};
use http::{StatusCode, Uri};

#[path = "support/memory.rs"]
#[expect(
    dead_code,
    reason = "the shared backend's write and MKCOL helpers serve other protocol suites"
)]
mod memory;

use memory::{Call, Memory};

const PREFIX: &str = "/webdav";
const MAXIMUM: Duration = Duration::from_hours(1);
const NO_CALLS: [Call; 0] = [];

fn header_map(pairs: &[(&str, &str)]) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for (name, value) in pairs {
        headers.append(
            HeaderName::from_bytes(name.as_bytes()).expect("header name"),
            HeaderValue::from_str(value).expect("header value"),
        );
    }
    headers
}

fn origin() -> DavRequestOrigin {
    "https://dav.example".parse().expect("origin")
}

fn head_with(method: DavMethod, headers: &HeaderMap) -> Result<DavRequestHead, DavProtocolError> {
    let uri: Uri = format!("{PREFIX}/a.txt").parse().expect("request URI");
    let origin = origin();
    let target = DavRequestHead::parse_target(&uri, PREFIX, &origin).expect("request target");
    DavRequestHead::parse_known_method(
        method,
        &target,
        headers,
        DavPropfindDepthPolicy::AllowInfinity,
    )
}

fn alice() -> DavPrincipal {
    DavPrincipal::Authenticated(DavPrincipalId::new("alice").expect("principal id"))
}

fn lockinfo() -> String {
    r#"<?xml version="1.0" encoding="utf-8"?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
  <D:owner><D:href>http://example.org/~alice/</D:href></D:owner>
</D:lockinfo>"#
        .to_owned()
}

fn send_lock(memory: &Memory, headers: HeaderMap, body: &str) -> DavResponse {
    let head = head_with(DavMethod::Lock, &headers).expect("LOCK head");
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
            alice(),
            body.as_bytes(),
            MAXIMUM,
            PREFIX,
        )
        .await
    })
}

fn send_unlock(memory: &Memory, headers: HeaderMap) -> DavResponse {
    let head = head_with(DavMethod::Unlock, &headers).expect("UNLOCK head");
    block_on(async {
        let target = memory
            .resolve(head.target())
            .await
            .expect("the memory backend resolves every path");
        let request = DavRequestResource::bind(&head, target).expect("the request's own path");
        unlock(memory, memory, &request, alice(), PREFIX).await
    })
}

fn body_text(response: &DavResponse) -> String {
    match &response.body {
        DavResponseBody::Bytes(bytes) => String::from_utf8(bytes.to_vec()).expect("UTF-8 body"),
        DavResponseBody::Empty => String::new(),
        DavResponseBody::Stream(_) | DavResponseBody::MultiStatus(_) => {
            panic!("LOCK and UNLOCK answer with a buffered body")
        }
    }
}

fn assert_bad_request(error: &DavProtocolError, message: &str) {
    assert_eq!(error.kind(), DavProtocolErrorKind::BadRequest, "{message}");
    assert_eq!(error.status(), StatusCode::BAD_REQUEST, "{message}");
    assert_eq!(error.message(), message);
}

/// Every parser reads `Depth` through one single-line rule, so each refuses two lines, equal or
/// not, whatever case the header name has. `PROPFIND` reports the malformed header before its
/// finite-depth policy.
#[test]
fn duplicate_depth_lines_are_bad_request_for_every_depth_parser() {
    let allow = DavPropfindDepthPolicy::AllowInfinity;
    let finite = DavPropfindDepthPolicy::FiniteOnly;
    for pairs in [
        &[("Depth", "0"), ("Depth", "1")][..],
        &[("Depth", "0"), ("Depth", "0")][..],
        &[("depth", "infinity"), ("DEPTH", "infinity")][..],
    ] {
        let headers = header_map(pairs);
        for error in [
            parse_propfind_depth(&headers, allow).expect_err("duplicate Depth"),
            parse_propfind_depth(&headers, finite).expect_err("duplicate Depth, finite-only"),
            parse_copy_depth(&headers).expect_err("duplicate Depth, COPY"),
            parse_move_depth(&headers).expect_err("duplicate Depth, MOVE"),
            parse_delete_depth(&headers).expect_err("duplicate Depth, DELETE"),
        ] {
            assert_bad_request(&error, "Invalid Depth header");
        }
    }
}

#[test]
fn request_heads_reject_duplicate_depth_when_they_read_it() {
    for method in [
        DavMethod::Propfind,
        DavMethod::Copy,
        DavMethod::Move,
        DavMethod::Delete,
    ] {
        let headers = header_map(&[("Depth", "0"), ("Depth", "0")]);
        let error = head_with(method, &headers)
            .expect_err("a repeated Depth must not reach the method runner");
        assert_bad_request(&error, "Invalid Depth header");
    }

    // LOCK acquire reads Depth in the method runner, not in the head.
    let memory = Memory::new(&[], &["/a.txt"]);
    let response = send_lock(
        &memory,
        header_map(&[("Depth", "0"), ("Depth", "infinity")]),
        &lockinfo(),
    );
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert!(body_text(&response).contains("Invalid Depth header"));
    assert_eq!(memory.calls(), NO_CALLS);
}

#[test]
fn duplicate_overwrite_lines_are_bad_request() {
    for pairs in [
        &[("Overwrite", "T"), ("Overwrite", "F")][..],
        &[("Overwrite", "T"), ("Overwrite", "T")][..],
        &[("overwrite", "F"), ("OVERWRITE", "f")][..],
    ] {
        let headers = header_map(pairs);
        let error = parse_overwrite(&headers).expect_err("duplicate Overwrite");
        assert_bad_request(&error, "Invalid Overwrite header");
    }

    for method in [DavMethod::Copy, DavMethod::Move] {
        let headers = header_map(&[
            ("Destination", "/webdav/a.txt"),
            ("Overwrite", "T"),
            ("Overwrite", "F"),
        ]);
        let error = head_with(method, &headers).expect_err("duplicate Overwrite in a head");
        assert_bad_request(&error, "Invalid Overwrite header");
    }
}

#[test]
fn duplicate_destination_lines_are_bad_request() {
    let origin = origin();
    for pairs in [
        &[
            ("Destination", "/webdav/a.txt"),
            ("Destination", "/webdav/b.txt"),
        ][..],
        &[
            ("Destination", "/webdav/a.txt"),
            ("Destination", "/webdav/a.txt"),
        ][..],
        &[
            ("destination", "/webdav/a.txt"),
            ("DESTINATION", "/webdav/b.txt"),
        ][..],
    ] {
        let headers = header_map(pairs);
        let error = destination_relative_path(&headers, PREFIX, &origin)
            .expect_err("duplicate Destination");
        assert_bad_request(&error, "Invalid Destination header");
    }

    for method in [DavMethod::Copy, DavMethod::Move] {
        let headers = header_map(&[
            ("Destination", "/webdav/a.txt"),
            ("Destination", "/webdav/b.txt"),
        ]);
        let error = head_with(method, &headers).expect_err("duplicate Destination in a head");
        assert_bad_request(&error, "Invalid Destination header");
    }
}

/// Every method's head parses `If`, not only those that read `Depth`; two lines are refused there
/// too, equal or not.
#[test]
fn duplicate_if_lines_are_bad_request_for_parsing_and_every_head() {
    for pairs in [
        &[("If", "(<urn:uuid:a>)"), ("If", "(<urn:uuid:b>)")][..],
        &[("If", "(<urn:uuid:a>)"), ("If", "(<urn:uuid:a>)")][..],
        &[("if", "(<urn:uuid:a>)"), ("IF", "(<urn:uuid:b>)")][..],
    ] {
        let headers = header_map(pairs);
        let error = parse_if_header(&headers).expect_err("duplicate If");
        assert_bad_request(&error, "Invalid If header");
        for method in [DavMethod::Put, DavMethod::Propfind, DavMethod::Lock] {
            let error = head_with(method, &headers).expect_err("duplicate If in a head");
            assert_bad_request(&error, "Invalid If header");
        }
    }
}

#[test]
fn duplicate_lock_token_lines_are_bad_request() {
    for pairs in [
        &[
            ("Lock-Token", "<urn:uuid:a>"),
            ("Lock-Token", "<urn:uuid:b>"),
        ][..],
        &[
            ("Lock-Token", "<urn:uuid:a>"),
            ("Lock-Token", "<urn:uuid:a>"),
        ][..],
        &[
            ("lock-token", "<urn:uuid:a>"),
            ("LOCK-TOKEN", "<urn:uuid:b>"),
        ][..],
    ] {
        let memory = Memory::new(&[], &["/a.txt"]);
        let response = send_unlock(&memory, header_map(pairs));
        assert_eq!(response.status, StatusCode::BAD_REQUEST, "{pairs:?}");
        assert!(
            body_text(&response).contains("Invalid Lock-Token header"),
            "{pairs:?}"
        );
        assert_eq!(memory.calls(), NO_CALLS, "{pairs:?}");
    }
}

/// `Timeout = "Timeout" ":" 1#TimeType` is a list field: lines combine in received order and keep
/// the first readable candidate, clamped to the maximum. An unreadable candidate is skipped as
/// within one comma-separated line; when no candidate is readable the request is 400.
#[test]
fn repeated_timeout_lines_combine_in_received_order() {
    for (pairs, granted) in [
        (
            &[("Timeout", "Second-999999999999"), ("Timeout", "Second-30")][..],
            MAXIMUM,
        ),
        (
            &[("Timeout", "Infinite"), ("Timeout", "Second-30")][..],
            MAXIMUM,
        ),
        (
            &[("Timeout", "Second-30"), ("Timeout", "Second-999999999999")][..],
            Duration::from_secs(30),
        ),
        (
            &[("Timeout", "Second-30"), ("Timeout", "Infinite")][..],
            Duration::from_secs(30),
        ),
        (
            &[("Timeout", "Second-abc"), ("Timeout", "Second-30")][..],
            Duration::from_secs(30),
        ),
        (
            &[("Timeout", "Extension"), ("Timeout", "Second-30")][..],
            Duration::from_secs(30),
        ),
        (
            &[
                ("Timeout", "Extension"),
                ("Timeout", "Second-45, Second-60"),
            ][..],
            Duration::from_secs(45),
        ),
        (
            &[("timeout", "Second-30"), ("TIMEOUT", "Second-60")][..],
            Duration::from_secs(30),
        ),
        (
            &[("Timeout", "Extension, Second-60"), ("Timeout", "Infinite")][..],
            Duration::from_secs(60),
        ),
        (
            &[("Timeout", "Extension, Second-60")][..],
            Duration::from_secs(60),
        ),
    ] {
        let memory = Memory::new(&[], &["/a.txt"]);
        let response = send_lock(&memory, header_map(pairs), &lockinfo());
        assert_eq!(response.status, StatusCode::OK, "{pairs:?}");
        assert!(
            matches!(
                memory.calls().as_slice(),
                [Call::Lock { timeout, .. }] if *timeout == granted
            ),
            "{pairs:?}: {:?}",
            memory.calls()
        );
        assert!(
            body_text(&response).contains(&format!("Second-{}", granted.as_secs())),
            "{pairs:?}: {}",
            body_text(&response)
        );
    }

    for pairs in [
        &[("Timeout", "Extension"), ("Timeout", "Nope")][..],
        &[("Timeout", ""), ("Timeout", "Second-")][..],
    ] {
        let memory = Memory::new(&[], &["/a.txt"]);
        let response = send_lock(&memory, header_map(pairs), &lockinfo());
        assert_eq!(response.status, StatusCode::BAD_REQUEST, "{pairs:?}");
        assert!(
            body_text(&response).contains("Invalid Timeout header"),
            "{pairs:?}"
        );
        assert_eq!(memory.calls(), NO_CALLS, "{pairs:?}");
    }
}

/// Every `Timeout` line must be UTF-8, even a later one after an `Infinite` candidate.
#[test]
fn a_non_utf8_timeout_line_is_400_beside_valid_lines() {
    let non_utf8 = HeaderValue::from_bytes(&[0xff]).expect("opaque header value");
    let valid = HeaderValue::from_static("Second-30");
    let infinite = HeaderValue::from_static("Infinite");
    for lines in [
        vec![valid.clone(), non_utf8.clone()],
        vec![non_utf8.clone(), valid.clone()],
        vec![infinite, non_utf8.clone(), valid.clone()],
    ] {
        let mut headers = HeaderMap::new();
        for value in lines {
            headers.append("Timeout", value);
        }
        let memory = Memory::new(&[], &["/a.txt"]);
        let response = send_lock(&memory, headers, &lockinfo());
        assert_eq!(response.status, StatusCode::BAD_REQUEST);
        assert!(body_text(&response).contains("Invalid Timeout header"));
        assert_eq!(memory.calls(), NO_CALLS);
    }
}

/// A single line and an absent header keep their behaviour for every method header.
#[test]
fn single_and_absent_method_headers_keep_their_semantics() {
    let allow = DavPropfindDepthPolicy::AllowInfinity;
    assert_eq!(
        parse_propfind_depth(&header_map(&[("Depth", "1")]), allow).expect("single Depth"),
        Depth::One
    );
    assert_eq!(
        parse_propfind_depth(&HeaderMap::new(), allow).expect("absent Depth"),
        Depth::Infinity
    );
    assert_eq!(
        parse_overwrite(&header_map(&[("Overwrite", "F")])).expect("single Overwrite"),
        DavOverwrite::Forbidden
    );
    assert_eq!(
        parse_overwrite(&HeaderMap::new()).expect("absent Overwrite"),
        DavOverwrite::Allowed
    );
    assert!(
        destination_relative_path(
            &header_map(&[("Destination", "/webdav/a.txt")]),
            PREFIX,
            &origin()
        )
        .is_ok()
    );
    let missing = destination_relative_path(&HeaderMap::new(), PREFIX, &origin())
        .expect_err("absent Destination");
    assert_bad_request(&missing, "Missing Destination header");
    assert!(
        parse_if_header(&header_map(&[("If", "(<urn:uuid:a>)")]))
            .expect("single If")
            .is_some()
    );
    assert!(
        parse_if_header(&HeaderMap::new())
            .expect("absent If")
            .is_none()
    );

    let memory = Memory::new(&[], &["/a.txt"]);
    let response = send_unlock(&memory, header_map(&[("Lock-Token", "<urn:uuid:alice>")]));
    // The lock does not exist, so UNLOCK reaches its 409: the header itself parsed.
    assert_eq!(response.status, StatusCode::CONFLICT);
    let missing = Memory::new(&[], &["/a.txt"]);
    let response = send_unlock(&missing, HeaderMap::new());
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert!(body_text(&response).contains("Missing Lock-Token header"));
}
