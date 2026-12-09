//! Contract tests for lock preflight headers and `Lock` request parsing.

use std::time::Duration;

use aster_forge_webdav::{
    methods::lock::{
        DavLockPlan, DavLockPlanError, lock_acquire_conflict_response,
        lock_acquire_success_response, lock_discovery_element, lock_forbidden_response,
        lock_limit_response, lock_refresh_success_response, lock_xml_error_response,
        plan_lock_request, refresh_token_mismatch_response, unlock_success_response,
        unlock_token_mismatch_response, write_error_response,
    },
    path::DavPath,
    ports::backend::{DavBackendError, DavBackendErrorKind, DavLock, DavLockRefusal, DavLockScope},
    ports::credential::{DavPrincipal, DavPrincipalId},
    wire::headers::{DavProtocolErrorKind, DavTreeDepth, Depth, IfHeader, parse_if_header},
    wire::request::{DavMethod, DavRequestHead, DavRequestOrigin},
    wire::response::DavResponseBody,
};
use http::StatusCode;
use http::header::{HeaderMap, HeaderValue};

fn headers(name: &'static str, value: &'static str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(name, HeaderValue::from_static(value));
    headers
}

fn principal() -> DavPrincipal {
    DavPrincipal::Authenticated(DavPrincipalId::new("alice").expect("principal id"))
}

/// RFC 4918 §6.4 and §8.1: refused before the body is looked at, for a new lock and a refresh.
#[test]
fn rfc4918_6_4_anonymous_lock_requests_are_refused() {
    for body in [b"".as_slice(), b"not XML"] {
        assert!(matches!(
            plan_lock_request(
                &HeaderMap::new(),
                body,
                &request_head(Depth::Infinity, None),
                &DavPrincipal::Anonymous,
                Duration::from_mins(10),
            ),
            Err(DavLockPlanError::AnonymousPrincipal)
        ));
    }
}

/// RFC 4918 §9.10.6 and §9.11.1; a 423 for a submitted token does not ask for that token again.
#[test]
fn refused_lock_operations_have_their_own_responses() {
    let mismatch = refresh_token_mismatch_response().expect("refresh mismatch response");
    assert_eq!(mismatch.status, StatusCode::PRECONDITION_FAILED);
    let DavResponseBody::Bytes(body) = mismatch.body else {
        panic!("a refresh mismatch should have an XML body");
    };
    let body = String::from_utf8(body.to_vec()).expect("UTF-8 body");
    assert!(body.contains("lock-token-matches-request-uri"), "{body}");

    let conflict =
        lock_acquire_conflict_response("/webdav", &DavPath::new("/locked/").expect("lock root"))
            .expect("LOCK conflict response");
    assert_eq!(conflict.status, StatusCode::LOCKED);
    let DavResponseBody::Bytes(body) = conflict.body else {
        panic!("a LOCK conflict should have an XML body");
    };
    let body = String::from_utf8(body.to_vec()).expect("UTF-8 body");
    assert!(body.contains("no-conflicting-lock"), "{body}");
    assert!(body.contains("/webdav/locked/"), "{body}");

    let response = lock_forbidden_response();
    assert_eq!(response.status, StatusCode::FORBIDDEN);
    assert_eq!(response.headers.get("Cache-Control").unwrap(), "no-store");
}

/// A LOCK head for `/a.txt`, parsed as a transport does; the test sets its depth and `If`.
fn request_head(depth: Depth, if_header: Option<IfHeader>) -> DavRequestHead {
    let origin = DavRequestOrigin {
        scheme: "https".to_owned(),
        host: "dav.example".to_owned(),
    };
    let uri: http::Uri = "/webdav/a.txt".parse().expect("request URI");
    let target = DavRequestHead::parse_target(&uri, "/webdav", &origin).expect("request target");
    let mut head = DavRequestHead::parse_known_method(DavMethod::Lock, &target, &HeaderMap::new())
        .expect("request head");
    head.depth = Some(depth);
    head.if_header = if_header;
    head
}

#[test]
fn lock_plan_selects_acquire_with_parsed_body_depth_and_timeout() {
    let body = br#"<D:lockinfo xmlns:D="DAV:"><D:lockscope><D:shared/></D:lockscope><D:locktype><D:write/></D:locktype><D:owner>owner</D:owner></D:lockinfo>"#;
    // RFC 4918 §9.10.3: a LOCK has depth 0 or infinity.
    for (depth, expected) in [
        (Depth::Infinity, DavTreeDepth::Infinity),
        (Depth::Zero, DavTreeDepth::Zero),
    ] {
        let plan = plan_lock_request(
            &headers("Timeout", "Second-60"),
            body,
            &request_head(depth, None),
            &principal(),
            Duration::from_mins(10),
        )
        .expect("acquire plan");
        assert!(matches!(
            plan,
            DavLockPlan::Acquire {
                timeout,
                scope: DavLockScope::Shared,
                depth: planned,
                owner: Some(_),
            } if timeout == Duration::from_mins(1) && planned == expected
        ));
    }
}

/// RFC 4918 §9.10.3: `Depth: 1` is not a lock depth.
#[test]
fn rfc4918_9_10_3_a_lock_of_depth_one_is_refused() {
    let body = br#"<D:lockinfo xmlns:D="DAV:"><D:lockscope><D:exclusive/></D:lockscope><D:locktype><D:write/></D:locktype></D:lockinfo>"#;
    let error = plan_lock_request(
        &HeaderMap::new(),
        body,
        &request_head(Depth::One, None),
        &principal(),
        Duration::from_mins(10),
    )
    .expect_err("Depth: 1");
    assert!(matches!(
        error,
        DavLockPlanError::Protocol(error)
            if error.kind() == DavProtocolErrorKind::BadRequest
                && error.message() == "Invalid Depth header"
    ));
}

/// RFC 4918 §9.10.2: a refresh names its lock with a single token in `If`. Tags do not matter, and
/// the always-true condition of §10.4.8 is no lock token.
#[test]
fn rfc4918_9_10_2_refresh_requires_a_single_lock_token() {
    let plan = |value| {
        let if_header = parse_if_header(&headers("If", value))
            .expect("If grammar")
            .expect("If header");
        plan_lock_request(
            &HeaderMap::new(),
            &[],
            &request_head(Depth::Zero, Some(if_header)),
            &principal(),
            Duration::from_mins(10),
        )
    };
    for value in [
        "(<urn:uuid:a>)",
        "</webdav/> (<urn:uuid:a>)",
        "(<urn:uuid:a>) ([\"etag\"] <urn:uuid:a>)",
        "(<urn:uuid:a>) (Not <DAV:no-lock>)",
    ] {
        assert!(
            matches!(
                plan(value),
                Ok(DavLockPlan::Refresh { token, .. }) if token == "urn:uuid:a"
            ),
            "{value}"
        );
    }
    for value in [
        "</webdav/a.txt> (<urn:uuid:a>) </webdav/b.txt> (<urn:uuid:b>)",
        "([\"etag\"])",
        "(Not <DAV:no-lock>)",
    ] {
        assert!(
            matches!(
                plan(value),
                Err(DavLockPlanError::Protocol(error))
                    if error.kind() == DavProtocolErrorKind::BadRequest
            ),
            "{value}"
        );
    }

    let error = plan_lock_request(
        &HeaderMap::new(),
        &[],
        &request_head(Depth::Zero, None),
        &principal(),
        Duration::from_mins(10),
    )
    .expect_err("missing refresh token should fail");
    assert!(matches!(
        error,
        DavLockPlanError::Protocol(error) if error.kind() == DavProtocolErrorKind::BadRequest
    ));
}

#[test]
fn lock_success_responses_own_status_xml_and_lock_token_header_contract() {
    let lock = DavLock {
        token: "urn:uuid:lock".to_string(),
        path: Box::new(DavPath::new("/a.txt").expect("path")),
        creator: None,
        owner: None,
        timeout_at: None,
        timeout: Some(Duration::from_mins(1)),
        scope: DavLockScope::Exclusive,
        depth: DavTreeDepth::Zero,
    };
    let response = lock_acquire_success_response(&lock, "/webdav", false).expect("LOCK response");
    assert_eq!(response.status, StatusCode::CREATED);
    assert_eq!(
        response.headers.get("Lock-Token").unwrap(),
        "<urn:uuid:lock>"
    );
    assert_eq!(
        response.headers.get("Content-Type").unwrap(),
        "application/xml; charset=utf-8"
    );
    assert!(matches!(response.body, DavResponseBody::Bytes(_)));

    let refreshed = lock_refresh_success_response(&lock, "/webdav").expect("refresh response");
    assert_eq!(refreshed.status, StatusCode::OK);
    assert!(refreshed.headers.get("Lock-Token").is_none());

    let existing =
        lock_acquire_success_response(&lock, "/webdav", true).expect("existing resource response");
    assert_eq!(existing.status, StatusCode::OK);
    assert_eq!(
        existing.headers.get("Lock-Token").unwrap(),
        "<urn:uuid:lock>"
    );

    let discovery = lock_discovery_element(&[lock], "/webdav")
        .to_bytes()
        .expect("lockdiscovery XML");
    let discovery = String::from_utf8(discovery).expect("UTF-8 lockdiscovery XML");
    assert!(discovery.contains("/webdav/a.txt"));
    assert!(discovery.contains("urn:uuid:lock"));
}

#[test]
fn lock_and_unlock_failures_own_status_dav_error_and_cache_contract() {
    let path = DavPath::new("/folder/a b.txt").expect("path");
    let conflict = write_error_response(
        "/webdav",
        &DavLockRefusal::TokenNotSubmitted {
            lock_root: path.clone(),
        }
        .into(),
    );
    assert_eq!(conflict.status, StatusCode::LOCKED);
    assert_eq!(conflict.headers.get("Cache-Control").unwrap(), "no-store");
    let DavResponseBody::Bytes(body) = conflict.body else {
        panic!("conflict should have XML body");
    };
    let xml = String::from_utf8(body.to_vec()).expect("UTF-8 XML");
    assert!(xml.contains("lock-token-submitted"), "{xml}");
    assert!(xml.contains("/webdav/folder/a%20b.txt"), "{xml}");

    // The client sent the token already, so the response does not ask for it.
    let unusable = write_error_response(
        "/webdav",
        &DavLockRefusal::NotUsable { lock_root: path }.into(),
    );
    assert_eq!(unusable.status, StatusCode::LOCKED);
    assert_eq!(unusable.headers.get("Cache-Control").unwrap(), "no-store");
    assert!(matches!(unusable.body, DavResponseBody::Empty));

    let failed = DavBackendError::new(DavBackendErrorKind::InsufficientStorage).into();
    let failed = write_error_response("/webdav", &failed);
    assert_eq!(failed.status, StatusCode::INSUFFICIENT_STORAGE);

    let mismatch = unlock_token_mismatch_response().expect("mismatch response");
    assert_eq!(mismatch.status, StatusCode::CONFLICT);
    assert_eq!(mismatch.headers.get("Cache-Control").unwrap(), "no-store");
    let DavResponseBody::Bytes(body) = mismatch.body else {
        panic!("mismatch should have XML body");
    };
    let xml = String::from_utf8(body.to_vec()).expect("UTF-8 XML");
    assert!(xml.contains("lock-token-matches-request-uri"), "{xml}");
}

#[test]
fn unlock_success_and_lock_limit_are_explicitly_not_cacheable() {
    let success = unlock_success_response();
    assert_eq!(success.status, StatusCode::NO_CONTENT);
    assert_eq!(success.headers.get("Cache-Control").unwrap(), "no-store");

    let limit = lock_limit_response();
    assert_eq!(limit.status, StatusCode::INSUFFICIENT_STORAGE);
    assert_eq!(limit.headers.get("Cache-Control").unwrap(), "no-store");
    assert_eq!(
        limit.headers.get("Content-Type").unwrap(),
        "text/plain; charset=utf-8"
    );
}

#[test]
fn lock_xml_errors_are_mapped_by_the_protocol_layer() {
    let invalid =
        lock_xml_error_response(aster_forge_webdav::wire::xml::DavXmlError::InvalidGrammar)
            .expect("invalid LOCK response");
    assert_eq!(invalid.status, StatusCode::BAD_REQUEST);
    let DavResponseBody::Bytes(body) = invalid.body else {
        panic!("invalid LOCK should have text body");
    };
    assert_eq!(body.as_ref(), b"Invalid LOCK body");

    let external =
        lock_xml_error_response(aster_forge_webdav::wire::xml::DavXmlError::ExternalEntity)
            .expect("external entity response");
    assert_eq!(external.status, StatusCode::FORBIDDEN);
    let DavResponseBody::Bytes(body) = external.body else {
        panic!("external entity should have XML body");
    };
    assert!(
        String::from_utf8(body.to_vec())
            .unwrap()
            .contains("no-external-entities")
    );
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
        let lock = DavLock {
            token: "urn:uuid:covers".to_owned(),
            path: Box::new(DavPath::new(root).expect("lock root")),
            creator: None,
            owner: None,
            timeout_at: None,
            timeout: None,
            scope: DavLockScope::Exclusive,
            depth,
        };
        assert_eq!(
            lock.covers(&DavPath::new(path).expect("path")),
            covered,
            "lock on {root}, {depth:?}, against {path}"
        );
    }
}
