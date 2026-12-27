//! Range, If-Range and conditional request evaluation.

use super::*;

#[test]
fn head_ignores_even_an_unsatisfiable_range_and_never_selects_a_body() {
    let mut headers = HeaderMap::new();
    headers.insert(RANGE, HeaderValue::from_static("bytes=20-99"));
    let plan = plan_download_response(
        &headers,
        DavDownloadMethod::Head,
        20,
        "text/plain",
        None,
        representation_time(),
    )
    .expect("HEAD should ignore Range");

    assert_eq!(plan.response.status, StatusCode::OK);
    assert_eq!(plan.body, DavDownloadBody::Empty);
    assert_eq!(plan.response.headers.get(CONTENT_LENGTH).unwrap(), "20");
    assert!(plan.response.headers.get(CONTENT_RANGE).is_none());
}

#[test]
fn malformed_unsatisfiable_and_empty_ranges_return_complete_416_shells() {
    for (raw, content_length) in [("bytes=-0", 20), ("bytes=20-", 20), ("bytes=0-0", 0)] {
        let mut headers = HeaderMap::new();
        headers.insert(RANGE, HeaderValue::from_static(raw));
        let plan = plan_download_response(
            &headers,
            DavDownloadMethod::Get,
            content_length,
            "application/octet-stream",
            None,
            representation_time(),
        )
        .expect("invalid range should produce a response plan");

        assert_eq!(plan.response.status, StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(plan.body, DavDownloadBody::Empty);
        assert_eq!(
            plan.response
                .headers
                .get(CONTENT_RANGE)
                .unwrap()
                .to_str()
                .unwrap(),
            format!("bytes */{content_length}")
        );
        assert_eq!(plan.response.headers.get(ACCEPT_RANGES).unwrap(), "bytes");
        assert_eq!(
            plan.response.headers.get(LAST_MODIFIED).unwrap(),
            "Sun, 06 Nov 1994 08:49:37 GMT"
        );
        assert_eq!(
            plan.response.headers.get(CACHE_CONTROL).unwrap(),
            "no-store"
        );
    }
}

#[test]
fn conditional_outcomes_skip_range_evaluation() {
    let mut not_modified = HeaderMap::new();
    not_modified.insert(IF_NONE_MATCH, HeaderValue::from_static("\"etag-1\""));
    not_modified.insert(RANGE, HeaderValue::from_static("bytes=99-100"));
    let plan = plan_download_response(
        &not_modified,
        DavDownloadMethod::Get,
        20,
        "text/plain",
        Some("etag-1"),
        representation_time(),
    )
    .expect("304 skips Range");
    assert_eq!(plan.response.status, StatusCode::NOT_MODIFIED);
    assert!(plan.response.headers.get(CONTENT_RANGE).is_none());

    let mut failed = HeaderMap::new();
    failed.insert(IF_MATCH, HeaderValue::from_static("\"other\""));
    failed.insert(RANGE, HeaderValue::from_static("bytes=99-100"));
    let plan = plan_download_response(
        &failed,
        DavDownloadMethod::Get,
        20,
        "text/plain",
        Some("etag-1"),
        representation_time(),
    )
    .expect("412 skips Range");
    assert_eq!(plan.response.status, StatusCode::PRECONDITION_FAILED);
    assert!(plan.response.headers.get(CONTENT_RANGE).is_none());
}

#[test]
fn unsupported_and_multiple_ranges_fall_back_to_the_complete_representation() {
    for raw in ["items=0-1", "bytes=0-1,3-4"] {
        let mut headers = HeaderMap::new();
        headers.insert(RANGE, HeaderValue::from_static(raw));
        let plan = plan_download_response(
            &headers,
            DavDownloadMethod::Get,
            20,
            "application/octet-stream",
            None,
            representation_time(),
        )
        .expect("unsupported range form should be ignored");

        assert_eq!(plan.response.status, StatusCode::OK);
        assert_eq!(plan.body, full_download_body(20));
        assert_eq!(plan.response.headers.get(CONTENT_LENGTH).unwrap(), "20");
        assert!(plan.response.headers.get(CONTENT_RANGE).is_none());
    }
}

#[test]
fn if_range_requires_a_matching_strong_validator() {
    for (if_range, expected_status, expected_body) in [
        (
            "\"etag-1\"",
            StatusCode::PARTIAL_CONTENT,
            DavDownloadBody::Range(
                aster_forge_utils::http_range::HttpByteRange::new(0, 1, 20).unwrap(),
            ),
        ),
        ("\"other\"", StatusCode::OK, full_download_body(20)),
        ("W/\"etag-1\"", StatusCode::OK, full_download_body(20)),
        ("not-a-validator", StatusCode::OK, full_download_body(20)),
        // An equal date is still not a strong validator (RFC 9110 §8.8.2.2).
        (
            "Sun, 06 Nov 1994 08:49:37 GMT",
            StatusCode::OK,
            full_download_body(20),
        ),
        (
            "Sun, 06 Nov 1994 08:49:36 GMT",
            StatusCode::OK,
            full_download_body(20),
        ),
    ] {
        let mut headers = HeaderMap::new();
        headers.insert(RANGE, HeaderValue::from_static("bytes=0-1"));
        headers.insert(
            IF_RANGE,
            HeaderValue::from_str(if_range).expect("valid test header"),
        );
        let plan = plan_download_response(
            &headers,
            DavDownloadMethod::Get,
            20,
            "application/octet-stream",
            Some("etag-1"),
            representation_time(),
        )
        .expect("If-Range should plan");

        assert_eq!(plan.response.status, expected_status, "{if_range}");
        assert_eq!(plan.body, expected_body, "{if_range}");
    }
}

/// RFC 9110 §13.1.5: an HTTP-date `If-Range` is true only when the date is a strong validator
/// (§8.8.2.2). The planner knows only the modification time, never that the representation did
/// not change twice within that second, so a date is weak: the range is ignored and the full
/// representation is sent, with or without an `ETag`.
#[test]
fn rfc9110_13_1_5_if_range_date_is_weak_so_the_full_representation_is_sent() {
    for etag in [Some("etag-1"), None] {
        let mut headers = HeaderMap::new();
        headers.insert(RANGE, HeaderValue::from_static("bytes=0-1"));
        headers.insert(
            IF_RANGE,
            HeaderValue::from_static("Sun, 06 Nov 1994 08:49:37 GMT"),
        );
        let plan = plan_download_response(
            &headers,
            DavDownloadMethod::Get,
            20,
            "application/octet-stream",
            etag,
            representation_time(),
        )
        .expect("If-Range should plan");

        assert_eq!(plan.response.status, StatusCode::OK, "{etag:?}");
        assert_eq!(plan.body, full_download_body(20), "{etag:?}");
        assert!(plan.response.headers.get(CONTENT_RANGE).is_none());
    }
}

#[test]
fn conditional_downloads_plan_distinct_304_and_412_responses() {
    let mut not_modified = HeaderMap::new();
    not_modified.insert(IF_NONE_MATCH, HeaderValue::from_static("\"etag-1\""));
    let plan = plan_download_response(
        &not_modified,
        DavDownloadMethod::Get,
        20,
        "text/plain",
        Some("etag-1"),
        representation_time(),
    )
    .expect("matching If-None-Match should plan 304");
    assert_eq!(plan.response.status, StatusCode::NOT_MODIFIED);
    assert_eq!(plan.body, DavDownloadBody::Empty);
    assert_eq!(plan.response.headers.get(ETAG).unwrap(), "\"etag-1\"");
    assert!(plan.response.headers.get(CONTENT_LENGTH).is_none());

    let mut failed = HeaderMap::new();
    failed.insert(IF_MATCH, HeaderValue::from_static("\"other\""));
    let plan = plan_download_response(
        &failed,
        DavDownloadMethod::Get,
        20,
        "text/plain",
        Some("etag-1"),
        representation_time(),
    )
    .expect("mismatched If-Match should produce a response plan");
    assert_eq!(plan.response.status, StatusCode::PRECONDITION_FAILED);
    assert_eq!(plan.body, DavDownloadBody::Empty);
    assert_eq!(plan.response.headers.get(ETAG).unwrap(), "\"etag-1\"");
    assert_eq!(
        plan.response.headers.get(CACHE_CONTROL).unwrap(),
        "no-store"
    );
}

#[test]
fn invalid_product_metadata_is_not_misclassified_as_a_request_error() {
    let Err(error) = plan_download_response(
        &HeaderMap::new(),
        DavDownloadMethod::Get,
        20,
        "text/plain\ninvalid",
        None,
        representation_time(),
    ) else {
        panic!("invalid content type should fail response planning");
    };
    assert_eq!(error, DavDownloadPlanError::InvalidRepresentation);
}

#[test]
fn malformed_download_conditionals_remain_protocol_errors() {
    let mut headers = HeaderMap::new();
    headers.insert(IF_MATCH, HeaderValue::from_static("bare-etag"));
    let Err(error) = plan_download_response(
        &headers,
        DavDownloadMethod::Get,
        20,
        "text/plain",
        Some("etag-1"),
        representation_time(),
    ) else {
        panic!("malformed If-Match should remain a request error");
    };
    assert!(matches!(error, DavDownloadPlanError::Protocol(_)));
}

#[test]
fn non_utf8_range_fields_and_strong_if_range_boundaries_are_explicit() {
    let mut non_utf8_range = HeaderMap::new();
    non_utf8_range.insert(
        RANGE,
        HeaderValue::from_bytes(&[0xff]).expect("opaque Range value"),
    );
    let plan = plan_download_response(
        &non_utf8_range,
        DavDownloadMethod::Get,
        20,
        "text/plain",
        Some("etag-1"),
        representation_time(),
    )
    .expect("opaque Range produces a 416 plan");
    assert_eq!(plan.response.status, StatusCode::RANGE_NOT_SATISFIABLE);

    let plan = plan_download_response_with_multi_range(
        &non_utf8_range,
        DavDownloadMethod::Get,
        20,
        "text/plain",
        Some("etag-1"),
        representation_time(),
        generous_multi_range_policy(),
    )
    .expect("opaque multi-range produces a 416 plan");
    assert_eq!(plan.response.status, StatusCode::RANGE_NOT_SATISFIABLE);

    let mut non_utf8_if_range = HeaderMap::new();
    non_utf8_if_range.insert(RANGE, HeaderValue::from_static("bytes=0-1"));
    non_utf8_if_range.insert(
        IF_RANGE,
        HeaderValue::from_bytes(&[0xff]).expect("opaque If-Range value"),
    );
    let plan = plan_download_response(
        &non_utf8_if_range,
        DavDownloadMethod::Get,
        20,
        "text/plain",
        Some("etag-1"),
        representation_time(),
    )
    .expect("opaque If-Range is ignored");
    assert_eq!(plan.response.status, StatusCode::OK);
    assert_eq!(plan.body, full_download_body(20));

    for (current, candidate) in [(Some("etag-1"), "\"a\"b\""), (None, "\"etag-1\"")] {
        let mut headers = HeaderMap::new();
        headers.insert(RANGE, HeaderValue::from_static("bytes=0-1"));
        headers.insert(
            IF_RANGE,
            HeaderValue::from_str(candidate).expect("valid If-Range test value"),
        );
        let plan = plan_download_response(
            &headers,
            DavDownloadMethod::Get,
            20,
            "text/plain",
            current,
            representation_time(),
        )
        .expect("non-matching strong If-Range falls back to full response");
        assert_eq!(plan.response.status, StatusCode::OK, "{candidate}");
        assert_eq!(plan.body, full_download_body(20), "{candidate}");
    }
}

#[test]
fn direct_416_builder_handles_zero_and_maximum_representation_lengths() {
    for content_length in [0, u64::MAX] {
        let response = range_not_satisfiable_response(content_length);
        assert_eq!(response.status, StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(
            response
                .headers
                .get(CONTENT_RANGE)
                .unwrap()
                .to_str()
                .unwrap(),
            format!("bytes */{content_length}")
        );
    }
}

#[test]
fn protocol_and_backend_failures_are_mapped_by_forge() {
    let error = DavRequestHead::parse_target(
        &"/outside".parse::<Uri>().expect("URI"),
        "/webdav",
        &"https://dav.example"
            .parse::<DavRequestOrigin>()
            .expect("origin"),
    )
    .expect_err("outside mount should fail");
    let protocol = protocol_error_response(&error);
    assert_eq!(protocol.status, StatusCode::BAD_REQUEST);
    assert_eq!(protocol.headers.get(CACHE_CONTROL).unwrap(), "no-store");
    assert_eq!(
        protocol.headers.get(CONTENT_TYPE).unwrap(),
        "text/plain; charset=utf-8"
    );

    for (kind, expected) in [
        (DavBackendErrorKind::NotFound, StatusCode::NOT_FOUND),
        (DavBackendErrorKind::Forbidden, StatusCode::FORBIDDEN),
        (DavBackendErrorKind::Conflict, StatusCode::CONFLICT),
        (DavBackendErrorKind::AlreadyExists, StatusCode::CONFLICT),
        (
            DavBackendErrorKind::QuotaExceeded,
            StatusCode::INSUFFICIENT_STORAGE,
        ),
        (
            DavBackendErrorKind::StorageLimit,
            StatusCode::INSUFFICIENT_STORAGE,
        ),
        (
            DavBackendErrorKind::PayloadTooLarge,
            StatusCode::PAYLOAD_TOO_LARGE,
        ),
        (DavBackendErrorKind::InvalidInput, StatusCode::BAD_REQUEST),
        (
            DavBackendErrorKind::Unsupported,
            StatusCode::METHOD_NOT_ALLOWED,
        ),
        (
            DavBackendErrorKind::Internal,
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
    ] {
        let response = backend_error_response(&DavBackendError::new(kind));
        assert_eq!(response.status, expected);
        assert_eq!(response.headers.get(CACHE_CONTROL).unwrap(), "no-store");
    }
}

/// RFC 9110 §13.1.5 compares If-Range strongly, so a weak current tag never matches; RFC 9110
/// §8.8.3 renders it `W/"…"` on 304 and 412, and `If-None-Match` matches it weakly while
/// `If-Match` does not.
#[test]
fn weak_current_entity_tag_renders_weak_and_never_satisfies_if_range_or_if_match() {
    let metadata = || Metadata {
        length: 20,
        content_type: "text/plain",
        etag: Some("etag-1"),
        weak: true,
        modified: representation_time(),
    };
    let mut range = HeaderMap::new();
    range.insert(RANGE, HeaderValue::from_static("bytes=0-1"));
    range.insert(IF_RANGE, HeaderValue::from_static("\"etag-1\""));
    let plan = aster_forge_webdav::wire::response::plan_download_response(
        &range,
        DavDownloadMethod::Get,
        metadata(),
    )
    .map(Planned::from)
    .expect("If-Range should plan");
    assert_eq!(plan.response.status, StatusCode::OK);
    assert_eq!(plan.response.headers.get(ETAG).unwrap(), "W/\"etag-1\"");

    let mut not_modified = HeaderMap::new();
    not_modified.insert(IF_NONE_MATCH, HeaderValue::from_static("\"etag-1\""));
    let plan = aster_forge_webdav::wire::response::plan_download_response(
        &not_modified,
        DavDownloadMethod::Get,
        metadata(),
    )
    .map(Planned::from)
    .expect("If-None-Match should weakly match");
    assert_eq!(plan.response.status, StatusCode::NOT_MODIFIED);
    assert_eq!(plan.response.headers.get(ETAG).unwrap(), "W/\"etag-1\"");

    let mut failed = HeaderMap::new();
    failed.insert(IF_MATCH, HeaderValue::from_static("\"etag-1\""));
    let plan = aster_forge_webdav::wire::response::plan_download_response(
        &failed,
        DavDownloadMethod::Get,
        metadata(),
    )
    .map(Planned::from)
    .expect("If-Match should refuse a weak current tag");
    assert_eq!(plan.response.status, StatusCode::PRECONDITION_FAILED);
    assert_eq!(plan.response.headers.get(ETAG).unwrap(), "W/\"etag-1\"");
}
