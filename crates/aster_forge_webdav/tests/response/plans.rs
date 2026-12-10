//! Error responses and full, ranged and multi-range GET plans.

use super::*;

#[test]
fn options_and_method_not_allowed_share_the_canonical_method_set() {
    let snapshot = full_capability_snapshot();
    let options = options_response(&snapshot);
    assert_eq!(options.status, StatusCode::OK);
    assert_eq!(
        options.headers.get(ALLOW).unwrap(),
        "OPTIONS, GET, HEAD, PUT, PATCH, DELETE, MKCOL, COPY, MOVE, PROPFIND, PROPPATCH, LOCK, UNLOCK, REPORT, VERSION-CONTROL"
    );
    assert_eq!(
        options.headers.get("DAV").unwrap(),
        "1, 2, version-control, sabredav-partialupdate"
    );
    assert_eq!(options.headers.get("MS-Author-Via").unwrap(), "DAV");
    assert_eq!(
        options.headers.get("Accept-Patch").unwrap(),
        "application/x-sabredav-partialupdate"
    );

    let rejected = method_not_allowed_response(&snapshot);
    assert_eq!(rejected.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(
        rejected.headers.get(ALLOW).unwrap(),
        snapshot.allow_header()
    );
    assert_eq!(rejected.headers.get(CACHE_CONTROL).unwrap(), "no-store");
}

#[test]
fn body_policy_errors_preserve_status_body_and_cache_contracts() {
    let read = body_error_response(DavBodyError::ReadFailed);
    assert_eq!(read.status, StatusCode::BAD_REQUEST);
    assert_eq!(read.headers.get(CACHE_CONTROL).unwrap(), "no-store");
    assert_eq!(
        read.headers.get(CONTENT_TYPE).unwrap(),
        "text/plain; charset=utf-8"
    );
    assert!(matches!(read.body, DavResponseBody::Bytes(_)));

    let too_large = body_error_response(DavBodyError::BodyTooLarge);
    assert_eq!(too_large.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert!(matches!(too_large.body, DavResponseBody::Bytes(_)));

    let not_allowed = body_error_response(DavBodyError::BodyNotAllowed);
    assert_eq!(not_allowed.status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert!(not_allowed.headers.get(CONTENT_TYPE).is_none());
    assert!(matches!(not_allowed.body, DavResponseBody::Empty));
}

#[test]
fn xml_and_conditional_representation_errors_have_stable_responses() {
    for error in [DavXmlError::TooDeep, DavXmlError::Malformed] {
        let response = propfind_xml_error_response(error).expect("XML error response");
        assert_eq!(response.status, StatusCode::BAD_REQUEST);
        assert_eq!(response.headers.get(CACHE_CONTROL).unwrap(), "no-store");
        let DavResponseBody::Bytes(body) = response.body else {
            panic!("invalid XML should have a text body");
        };
        assert_eq!(body.as_ref(), b"Invalid XML body");
    }

    let response = conditional_plan_error_response(&DavConditionalPlanError::InvalidRepresentation);
    assert_eq!(response.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(response.headers.get(CACHE_CONTROL).unwrap(), "no-store");
    assert!(matches!(response.body, DavResponseBody::Empty));
}

#[test]
fn full_get_plan_contains_complete_response_and_storage_contract() {
    let plan = plan_download_response(
        &HeaderMap::new(),
        DavDownloadMethod::Get,
        20,
        "application/octet-stream",
        Some("etag-1"),
        representation_time(),
    )
    .expect("full GET should plan");

    assert_eq!(plan.response.status, StatusCode::OK);
    assert_eq!(plan.body, full_download_body(20));
    assert_eq!(plan.response.headers.get(CONTENT_LENGTH).unwrap(), "20");
    assert_eq!(
        plan.response.headers.get(CONTENT_TYPE).unwrap(),
        "application/octet-stream"
    );
    assert_eq!(plan.response.headers.get(ACCEPT_RANGES).unwrap(), "bytes");
    assert_eq!(
        plan.response.headers.get(CONTENT_ENCODING).unwrap(),
        "identity"
    );
    assert_eq!(plan.response.headers.get(ETAG).unwrap(), "\"etag-1\"");
    assert_eq!(
        plan.response.headers.get(LAST_MODIFIED).unwrap(),
        "Sun, 06 Nov 1994 08:49:37 GMT"
    );
    assert!(matches!(plan.response.body, DavResponseBody::Empty));
}

#[test]
fn ranged_get_plan_selects_exact_storage_offset_and_response_headers() {
    let mut headers = HeaderMap::new();
    headers.insert(RANGE, HeaderValue::from_static("  BYTES=5-99"));
    let plan = plan_download_response(
        &headers,
        DavDownloadMethod::Get,
        20,
        "video/mp4",
        None,
        representation_time(),
    )
    .expect("range GET should plan");

    assert_eq!(plan.response.status, StatusCode::PARTIAL_CONTENT);
    let DavDownloadBody::Range(range) = plan.body else {
        panic!("range GET should select a storage range");
    };
    assert_eq!((range.start(), range.length()), (5, 15));
    assert_eq!(plan.response.headers.get(CONTENT_LENGTH).unwrap(), "15");
    assert_eq!(
        plan.response.headers.get(CONTENT_RANGE).unwrap(),
        "bytes 5-19/20"
    );
}

#[test]
fn bounded_multi_range_plan_preserves_order_and_rfc_header_contract() {
    let mut headers = HeaderMap::new();
    headers.insert(RANGE, HeaderValue::from_static("bytes=10-12, 50-, -5, 0-1"));
    let plan = plan_download_response_with_multi_range(
        &headers,
        DavDownloadMethod::Get,
        20,
        "text/plain",
        Some("etag-1"),
        representation_time(),
        generous_multi_range_policy(),
    )
    .expect("bounded multi-range should plan");

    assert_eq!(plan.response.status, StatusCode::PARTIAL_CONTENT);
    assert!(plan.response.headers.get(CONTENT_RANGE).is_none());
    assert!(
        plan.response
            .headers
            .get(CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("multipart/byteranges; boundary=aster-forge-")
    );
    let DavDownloadBody::Multipart(multipart) = &plan.body else {
        panic!("multiple requested ranges should select multipart");
    };
    assert_eq!(multipart.requested_range_count(), 4);
    assert_eq!(multipart.selected_length(), 10);
    assert_eq!(
        multipart
            .segments()
            .iter()
            .map(aster_forge_webdav::wire::response::DavMultipartSegmentPlan::range)
            .collect::<Vec<_>>(),
        vec![
            aster_forge_utils::http_range::HttpByteRange::new(10, 12, 20).unwrap(),
            aster_forge_utils::http_range::HttpByteRange::new(15, 19, 20).unwrap(),
            aster_forge_utils::http_range::HttpByteRange::new(0, 1, 20).unwrap(),
        ]
    );
    assert_eq!(
        plan.response.headers.get(CONTENT_LENGTH).unwrap(),
        multipart.expected_length().to_string().as_str()
    );
}

#[test]
fn multi_range_policy_keeps_one_raw_range_on_the_single_part_path() {
    let mut headers = HeaderMap::new();
    headers.insert(RANGE, HeaderValue::from_static("bytes=5-9"));
    let plan = plan_download_response_with_multi_range(
        &headers,
        DavDownloadMethod::Get,
        20,
        "application/octet-stream",
        None,
        representation_time(),
        generous_multi_range_policy(),
    )
    .expect("single range should plan");

    let DavDownloadBody::Range(range) = plan.body else {
        panic!("one raw range must not generate multipart");
    };
    assert_eq!((range.start(), range.end()), (5, 9));
    assert_eq!(
        plan.response.headers.get(CONTENT_RANGE).unwrap(),
        "bytes 5-9/20"
    );
    assert_eq!(
        plan.response.headers.get(CONTENT_TYPE).unwrap(),
        "application/octet-stream"
    );
}

#[test]
fn multi_range_coalescing_handles_overlap_adjacency_nearby_gaps_and_request_order() {
    let cases = [
        (
            "bytes=100-109,0-9,8-100,200-204,205-209,212-214",
            0,
            vec![(0, 109), (200, 209), (212, 214)],
        ),
        (
            "bytes=100-109,0-9,8-100,200-204,205-209,212-214",
            2,
            vec![(0, 109), (200, 214)],
        ),
        ("bytes=10-19,100-109,0-11", 0, vec![(0, 19), (100, 109)]),
    ];
    for (raw, gap, expected) in cases {
        let mut headers = HeaderMap::new();
        headers.insert(RANGE, HeaderValue::from_str(raw).expect("range header"));
        let plan = plan_download_response_with_multi_range(
            &headers,
            DavDownloadMethod::Get,
            300,
            "application/octet-stream",
            None,
            representation_time(),
            multi_range_policy(
                DavMultiRangeLimits::new(4096, 16, 16, 300, 16),
                gap,
                DavRangeLimitBehavior::RangeNotSatisfiable,
            ),
        )
        .expect("coalesced range plan");
        let DavDownloadBody::Multipart(multipart) = plan.body else {
            panic!("multiple ranges remain a multipart response");
        };
        assert_eq!(
            multipart
                .segments()
                .iter()
                .map(|segment| {
                    let range = segment.range();
                    (range.start(), range.end())
                })
                .collect::<Vec<_>>(),
            expected,
            "gap={gap}"
        );
    }
}

#[test]
fn multi_range_limits_are_exact_and_select_typed_ignore_or_reject_behavior() {
    let raw = "bytes=0-1,10-11";
    let mut headers = HeaderMap::new();
    headers.insert(RANGE, HeaderValue::from_static(raw));
    let exact = DavMultiRangeLimits::new(raw.len(), 2, 2, 4, 2);
    let plan = plan_download_response_with_multi_range(
        &headers,
        DavDownloadMethod::Get,
        20,
        "text/plain",
        None,
        representation_time(),
        multi_range_policy(exact, 0, DavRangeLimitBehavior::RangeNotSatisfiable),
    )
    .expect("exact hard limits should pass");
    assert_eq!(plan.response.status, StatusCode::PARTIAL_CONTENT);

    let rejected_limits = [
        DavMultiRangeLimits::new(raw.len() - 1, 2, 2, 4, 2),
        DavMultiRangeLimits::new(raw.len(), 1, 2, 4, 2),
        DavMultiRangeLimits::new(raw.len(), 2, 1, 4, 2),
        DavMultiRangeLimits::new(raw.len(), 2, 2, 3, 2),
        DavMultiRangeLimits::new(raw.len(), 2, 2, 4, 1),
    ];
    for limits in rejected_limits {
        let plan = plan_download_response_with_multi_range(
            &headers,
            DavDownloadMethod::Get,
            20,
            "text/plain",
            None,
            representation_time(),
            multi_range_policy(limits, 0, DavRangeLimitBehavior::RangeNotSatisfiable),
        )
        .expect("limit rejection should be a response plan");
        assert_eq!(plan.response.status, StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(plan.body, DavDownloadBody::Empty);
    }

    let ignored = plan_download_response_with_multi_range(
        &headers,
        DavDownloadMethod::Get,
        20,
        "text/plain",
        None,
        representation_time(),
        multi_range_policy(
            DavMultiRangeLimits::new(raw.len(), 1, 1, 1, 1),
            0,
            DavRangeLimitBehavior::IgnoreRange,
        ),
    )
    .expect("limit ignore should plan a complete response");
    assert_eq!(ignored.response.status, StatusCode::OK);
    assert_eq!(ignored.body, full_download_body(20));
}

#[test]
fn multi_range_rejects_duplicate_or_malformed_fields_and_ignores_unknown_units() {
    let full = plan_download_response_with_multi_range(
        &HeaderMap::new(),
        DavDownloadMethod::Get,
        20,
        "text/plain",
        None,
        representation_time(),
        generous_multi_range_policy(),
    )
    .expect("absent Range should plan the complete representation");
    assert_eq!(full.response.status, StatusCode::OK);
    assert_eq!(full.body, full_download_body(20));

    let mut duplicate = HeaderMap::new();
    duplicate.append(RANGE, HeaderValue::from_static("bytes=0-1"));
    duplicate.append(RANGE, HeaderValue::from_static("bytes=10-11"));
    let duplicate = plan_download_response_with_multi_range(
        &duplicate,
        DavDownloadMethod::Get,
        20,
        "text/plain",
        None,
        representation_time(),
        generous_multi_range_policy(),
    )
    .expect("duplicate fields should plan a rejection");
    assert_eq!(duplicate.response.status, StatusCode::RANGE_NOT_SATISFIABLE);

    for (raw, expected) in [
        ("bytes=0-1,broken", StatusCode::RANGE_NOT_SATISFIABLE),
        ("bytes=100-200,300-400", StatusCode::RANGE_NOT_SATISFIABLE),
        ("items=0-1,10-11", StatusCode::OK),
    ] {
        let mut headers = HeaderMap::new();
        headers.insert(RANGE, HeaderValue::from_str(raw).expect("range header"));
        let plan = plan_download_response_with_multi_range(
            &headers,
            DavDownloadMethod::Get,
            20,
            "text/plain",
            None,
            representation_time(),
            generous_multi_range_policy(),
        )
        .expect("range result should plan");
        assert_eq!(plan.response.status, expected, "{raw}");
    }
}
