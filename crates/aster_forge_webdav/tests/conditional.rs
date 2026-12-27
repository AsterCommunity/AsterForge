//! Contract tests for conditional requests:
//! `If`, `If-Match`, `If-None-Match`, and state-resolver interactions.

#![expect(
    clippy::arithmetic_side_effects,
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use aster_forge_utils::http_validators::Existence;
use std::time::{Duration, UNIX_EPOCH};

use aster_forge_webdav::{
    methods::conditional::{
        DavConditionalEvaluationError, DavConditionalOutcome, DavConditionalPlan,
        DavConditionalPlanError, DavConditionalResource, DavRangeEvaluation, plan_conditionals,
        plan_http_conditionals,
    },
    path::DavPath,
    ports::backend::{
        DavBackendError, DavEntityTag, DavIfResourceState, DavIfStateResolver, DavRequestResource,
        DavResolve, DavResolveError, DavTarget,
    },
    wire::headers::{DavProtocolErrorKind, IfHeader},
    wire::request::{DavMethod, DavRequestHead, DavRequestOrigin},
    wire::response::protocol_error_response,
};
use http::header::{
    ETAG, HeaderName, IF_MATCH, IF_MODIFIED_SINCE, IF_NONE_MATCH, IF_UNMODIFIED_SINCE,
    LAST_MODIFIED,
};
use http::{HeaderMap, HeaderValue, StatusCode};

fn modified() -> std::time::SystemTime {
    UNIX_EPOCH + Duration::from_secs(2_000_000)
}

/// A strong entity tag for the whole test: the conditional plans borrow it.
fn tag(value: &'static str) -> &'static DavEntityTag {
    Box::leak(Box::new(DavEntityTag::new(value).expect("entity tag")))
}

/// A weak entity tag for the whole test: the conditional plans borrow it.
fn weak_tag(value: &'static str) -> &'static DavEntityTag {
    Box::leak(Box::new(DavEntityTag::weak(value).expect("entity tag")))
}

fn mapped(etag: Option<&'static str>) -> DavConditionalResource<'static> {
    DavConditionalResource {
        existence: Existence::Exists,
        etag: etag.map(tag),
        last_modified: Some(modified()),
    }
}

fn headers(name: HeaderName, value: &'static str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(name, HeaderValue::from_static(value));
    headers
}

#[test]
fn get_head_and_unsafe_methods_select_distinct_matching_outcomes() {
    let headers = headers(IF_NONE_MATCH, "\"v1\"");
    for method in [DavMethod::Get, DavMethod::Head] {
        let plan = plan_http_conditionals(method, &headers, mapped(Some("v1")))
            .expect("retrieval conditions");
        assert_eq!(plan.outcome, DavConditionalOutcome::NotModified);
        assert_eq!(plan.range, DavRangeEvaluation::Skip);
    }
    for method in [
        DavMethod::Put,
        DavMethod::Delete,
        DavMethod::Copy,
        DavMethod::Move,
        DavMethod::Lock,
    ] {
        let plan = plan_http_conditionals(method, &headers, mapped(Some("v1")))
            .expect("unsafe conditions");
        assert_eq!(plan.outcome, DavConditionalOutcome::PreconditionFailed);
        assert_eq!(plan.range, DavRangeEvaluation::Skip);
    }
}

#[test]
fn all_supported_methods_have_explicit_range_and_matching_semantics() {
    for method in [
        DavMethod::Options,
        DavMethod::Propfind,
        DavMethod::Proppatch,
        DavMethod::Get,
        DavMethod::Head,
        DavMethod::Put,
        DavMethod::Mkcol,
        DavMethod::Delete,
        DavMethod::Copy,
        DavMethod::Move,
        DavMethod::Lock,
        DavMethod::Unlock,
        DavMethod::Report,
        DavMethod::VersionControl,
    ] {
        let proceed = plan_http_conditionals(method, &HeaderMap::new(), mapped(Some("v1")))
            .expect("unconditional method plan");
        assert_eq!(proceed.outcome, DavConditionalOutcome::Proceed);
        assert_eq!(
            proceed.range,
            if method == DavMethod::Get {
                DavRangeEvaluation::Evaluate
            } else {
                DavRangeEvaluation::Skip
            },
            "{method:?}"
        );

        let matched = plan_http_conditionals(
            method,
            &headers(IF_NONE_MATCH, "\"v1\""),
            mapped(Some("v1")),
        )
        .expect("matching method plan");
        let expected = if matches!(method, DavMethod::Get | DavMethod::Head) {
            DavConditionalOutcome::NotModified
        } else {
            DavConditionalOutcome::PreconditionFailed
        };
        assert_eq!(matched.outcome, expected, "{method:?}");
        assert_eq!(matched.range, DavRangeEvaluation::Skip, "{method:?}");
    }
}

#[test]
fn wildcard_conditions_distinguish_mapped_and_unmapped_targets() {
    let if_match = headers(IF_MATCH, "*");
    assert_eq!(
        plan_http_conditionals(DavMethod::Put, &if_match, mapped(None))
            .expect("mapped wildcard")
            .outcome,
        DavConditionalOutcome::Proceed
    );
    assert_eq!(
        plan_http_conditionals(DavMethod::Put, &if_match, DavConditionalResource::missing())
            .expect("unmapped wildcard")
            .outcome,
        DavConditionalOutcome::PreconditionFailed
    );

    let if_none_match = headers(IF_NONE_MATCH, "*");
    assert_eq!(
        plan_http_conditionals(DavMethod::Put, &if_none_match, mapped(None))
            .expect("mapped none wildcard")
            .outcome,
        DavConditionalOutcome::PreconditionFailed
    );
    assert_eq!(
        plan_http_conditionals(
            DavMethod::Put,
            &if_none_match,
            DavConditionalResource::missing(),
        )
        .expect("unmapped none wildcard")
        .outcome,
        DavConditionalOutcome::Proceed
    );
}

#[test]
fn empty_etag_lists_follow_rfc_zero_member_condition_semantics() {
    let if_match = headers(IF_MATCH, "");
    assert_eq!(
        plan_http_conditionals(DavMethod::Put, &if_match, mapped(Some("v1")))
            .expect("empty If-Match list")
            .outcome,
        DavConditionalOutcome::PreconditionFailed
    );

    let if_none_match = headers(IF_NONE_MATCH, "");
    assert_eq!(
        plan_http_conditionals(DavMethod::Get, &if_none_match, mapped(Some("v1")))
            .expect("empty If-None-Match list")
            .outcome,
        DavConditionalOutcome::Proceed
    );
}

#[test]
fn etag_lists_use_strong_if_match_and_weak_if_none_match_comparison() {
    let strong = headers(IF_MATCH, "W/\"v1\", \"v2\"");
    assert_eq!(
        plan_http_conditionals(DavMethod::Put, &strong, mapped(Some("v1")))
            .expect("valid strong list")
            .outcome,
        DavConditionalOutcome::PreconditionFailed
    );
    let matching_strong = headers(IF_MATCH, "W/\"other\", \"v1\"");
    assert_eq!(
        plan_http_conditionals(DavMethod::Put, &matching_strong, mapped(Some("v1")),)
            .expect("matching strong list")
            .outcome,
        DavConditionalOutcome::Proceed
    );

    let weak = headers(IF_NONE_MATCH, "W/\"v1\", \"v2\"");
    assert_eq!(
        plan_http_conditionals(DavMethod::Get, &weak, mapped(Some("v1")))
            .expect("valid weak list")
            .outcome,
        DavConditionalOutcome::NotModified
    );
}

#[test]
fn etag_headers_suppress_their_date_fallbacks() {
    let mut if_match = headers(IF_MATCH, "\"v1\"");
    if_match.insert(IF_UNMODIFIED_SINCE, HeaderValue::from_static("not a date"));
    assert_eq!(
        plan_http_conditionals(DavMethod::Put, &if_match, mapped(Some("v1")))
            .expect("If-Match suppresses date parsing")
            .outcome,
        DavConditionalOutcome::Proceed
    );

    let mut if_none_match = headers(IF_NONE_MATCH, "\"different\"");
    if_none_match.insert(IF_MODIFIED_SINCE, HeaderValue::from_static("not a date"));
    assert_eq!(
        plan_http_conditionals(DavMethod::Get, &if_none_match, mapped(Some("v1")),)
            .expect("If-None-Match suppresses date parsing")
            .outcome,
        DavConditionalOutcome::Proceed
    );
}

#[test]
fn earlier_failed_preconditions_short_circuit_later_invalid_fields() {
    let mut if_match_headers = headers(IF_MATCH, "\"different\"");
    if_match_headers.insert(IF_NONE_MATCH, HeaderValue::from_static("bare-etag"));
    assert_eq!(
        plan_http_conditionals(DavMethod::Put, &if_match_headers, mapped(Some("v1")))
            .expect("failed If-Match short-circuits If-None-Match parsing")
            .outcome,
        DavConditionalOutcome::PreconditionFailed
    );

    let mut date_headers = headers(IF_UNMODIFIED_SINCE, "Thu, 01 Jan 1970 00:00:00 GMT");
    date_headers.insert(IF_NONE_MATCH, HeaderValue::from_static("bare-etag"));
    assert_eq!(
        plan_http_conditionals(DavMethod::Delete, &date_headers, mapped(Some("v1")))
            .expect("failed date short-circuits If-None-Match parsing")
            .outcome,
        DavConditionalOutcome::PreconditionFailed
    );
}

#[test]
fn invalid_or_repeated_date_fields_are_ignored_per_rfc_9110() {
    for name in [IF_UNMODIFIED_SINCE, IF_MODIFIED_SINCE] {
        let invalid = headers(name.clone(), "not a date");
        assert_eq!(
            plan_http_conditionals(DavMethod::Get, &invalid, mapped(Some("v1")))
                .expect("invalid HTTP-date is ignored")
                .outcome,
            DavConditionalOutcome::Proceed
        );

        let mut repeated = HeaderMap::new();
        repeated.append(
            name.clone(),
            HeaderValue::from_static("Thu, 01 Jan 1970 00:00:00 GMT"),
        );
        repeated.append(
            name,
            HeaderValue::from_static("Sat, 24 Jan 1970 03:33:20 GMT"),
        );
        assert_eq!(
            plan_http_conditionals(DavMethod::Get, &repeated, mapped(Some("v1")))
                .expect("date lists are ignored")
                .outcome,
            DavConditionalOutcome::Proceed
        );
    }

    let without_modified = DavConditionalResource {
        existence: Existence::Exists,
        etag: Some(tag("v1")),
        last_modified: None,
    };
    assert_eq!(
        plan_http_conditionals(
            DavMethod::Put,
            &headers(IF_UNMODIFIED_SINCE, "Thu, 01 Jan 1970 00:00:00 GMT",),
            without_modified,
        )
        .expect("missing modification date ignores the condition")
        .outcome,
        DavConditionalOutcome::Proceed
    );

    for name in [IF_UNMODIFIED_SINCE, IF_MODIFIED_SINCE] {
        let mut non_utf8 = HeaderMap::new();
        non_utf8.insert(
            name,
            HeaderValue::from_bytes(&[0xff]).expect("opaque date field value"),
        );
        assert_eq!(
            plan_http_conditionals(DavMethod::Get, &non_utf8, mapped(Some("v1")))
                .expect("non-UTF-8 HTTP-date is ignored")
                .outcome,
            DavConditionalOutcome::Proceed
        );
    }
}

#[test]
fn unsafe_methods_apply_if_unmodified_since_without_if_match() {
    let headers = headers(IF_UNMODIFIED_SINCE, "Thu, 01 Jan 1970 00:00:00 GMT");
    for method in [
        DavMethod::Put,
        DavMethod::Delete,
        DavMethod::Copy,
        DavMethod::Move,
        DavMethod::Lock,
    ] {
        assert_eq!(
            plan_http_conditionals(method, &headers, mapped(Some("v1")))
                .expect("valid date")
                .outcome,
            DavConditionalOutcome::PreconditionFailed,
            "{method:?}"
        );
    }
}

#[test]
fn retrieval_methods_return_not_modified_for_a_fresh_if_modified_since() {
    let request_headers = headers(IF_MODIFIED_SINCE, "Sat, 24 Jan 1970 03:33:20 GMT");
    for method in [DavMethod::Get, DavMethod::Head] {
        let plan = plan_http_conditionals(method, &request_headers, mapped(Some("v1")))
            .expect("valid If-Modified-Since");
        assert_eq!(plan.outcome, DavConditionalOutcome::NotModified);
        assert_eq!(plan.range, DavRangeEvaluation::Skip);
    }

    let request_headers = headers(IF_MODIFIED_SINCE, "Thu, 01 Jan 1970 00:00:00 GMT");
    for method in [DavMethod::Get, DavMethod::Head] {
        let plan = plan_http_conditionals(method, &request_headers, mapped(Some("v1")))
            .expect("stale If-Modified-Since");
        assert_eq!(plan.outcome, DavConditionalOutcome::Proceed);
        assert_eq!(
            plan.range,
            if method == DavMethod::Get {
                DavRangeEvaluation::Evaluate
            } else {
                DavRangeEvaluation::Skip
            }
        );
    }
}

#[test]
fn http_dates_compare_at_one_second_resolution_and_validate_metadata_only_when_needed() {
    let exact = DavConditionalResource {
        existence: Existence::Exists,
        etag: None,
        last_modified: Some(UNIX_EPOCH + Duration::from_millis(1_999)),
    };
    assert_eq!(
        plan_http_conditionals(
            DavMethod::Put,
            &headers(IF_UNMODIFIED_SINCE, "Thu, 01 Jan 1970 00:00:01 GMT",),
            exact,
        )
        .expect("subsecond values use HTTP-date resolution")
        .outcome,
        DavConditionalOutcome::Proceed
    );

    let pre_epoch = DavConditionalResource {
        existence: Existence::Exists,
        etag: Some(tag("v1")),
        last_modified: Some(UNIX_EPOCH - Duration::from_secs(2)),
    };
    let plan = plan_http_conditionals(DavMethod::Get, &HeaderMap::new(), pre_epoch)
        .expect("unconditional requests skip an unrenderable date");
    assert_eq!(plan.outcome, DavConditionalOutcome::Proceed);
    let mut response_headers = HeaderMap::new();
    plan.apply_response_headers(StatusCode::OK, &mut response_headers);
    assert_eq!(response_headers.get(ETAG).expect("valid ETag"), "\"v1\"");
    assert!(response_headers.get(LAST_MODIFIED).is_none());
    assert!(matches!(
        plan_http_conditionals(
            DavMethod::Get,
            &headers(IF_MODIFIED_SINCE, "Thu, 01 Jan 1970 00:00:00 GMT"),
            pre_epoch,
        ),
        Err(DavConditionalPlanError::InvalidRepresentation)
    ));

    let after_http_date_range = DavConditionalResource {
        existence: Existence::Exists,
        etag: None,
        last_modified: Some(UNIX_EPOCH + Duration::from_hours(70_389_528)),
    };
    let plan = plan_http_conditionals(DavMethod::Get, &HeaderMap::new(), after_http_date_range)
        .expect("unconditional requests skip all unrenderable validators");
    let mut response_headers = HeaderMap::new();
    plan.apply_response_headers(StatusCode::OK, &mut response_headers);
    assert!(response_headers.is_empty());
    assert!(matches!(
        plan_http_conditionals(
            DavMethod::Put,
            &headers(IF_UNMODIFIED_SINCE, "Thu, 01 Jan 1970 00:00:00 GMT"),
            after_http_date_range,
        ),
        Err(DavConditionalPlanError::InvalidRepresentation)
    ));
}

/// One entity-tag shape: the opaque value without quotes or a weakness indicator (RFC 9110
/// §8.8.3 `etagc`). A quoted or already-prefixed tag, or one with a character a header cannot
/// carry, is refused where the backend makes it, so no response can carry a different rendering.
#[test]
fn entity_tags_take_the_bare_opaque_shape_only() {
    for refused in [
        "\"v1\"",
        "W/\"v1\"",
        "invalid\netag",
        "space here",
        "caf\u{e9}",
    ] {
        assert!(DavEntityTag::new(refused).is_err(), "{refused:?}");
        assert!(DavEntityTag::weak(refused).is_err(), "{refused:?}");
    }
    let plan = plan_http_conditionals(DavMethod::Get, &HeaderMap::new(), mapped(Some("v1")))
        .expect("conditional plan");
    let mut response_headers = HeaderMap::new();
    plan.apply_response_headers(StatusCode::OK, &mut response_headers);
    assert_eq!(response_headers.get(ETAG).expect("ETag"), "\"v1\"");

    let weak = DavEntityTag::weak("v1").expect("weak entity tag");
    assert!(weak.is_weak());
    assert_eq!(weak.as_str(), "v1");
    assert_eq!(weak.quoted(), "W/\"v1\"");
}

/// RFC 9110 §8.8.3: a validator that does not meet the strong-validator rule is marked weak and
/// renders `W/"…"`; it satisfies `If-None-Match` (weak comparison) but never `If-Match` (strong).
#[test]
fn weak_entity_tags_render_weak_and_compare_through_the_right_function() {
    let resource = DavConditionalResource {
        existence: Existence::Exists,
        etag: Some(weak_tag("v1")),
        last_modified: Some(modified()),
    };
    let if_match = plan_http_conditionals(DavMethod::Put, &headers(IF_MATCH, "\"v1\""), resource)
        .expect("If-Match against a weak current tag");
    assert_eq!(if_match.outcome, DavConditionalOutcome::PreconditionFailed);
    let weak_candidate =
        plan_http_conditionals(DavMethod::Put, &headers(IF_MATCH, "W/\"v1\""), resource)
            .expect("If-Match with a weak candidate");
    assert_eq!(
        weak_candidate.outcome,
        DavConditionalOutcome::PreconditionFailed
    );

    let if_none_match =
        plan_http_conditionals(DavMethod::Get, &headers(IF_NONE_MATCH, "\"v1\""), resource)
            .expect("If-None-Match against a weak current tag");
    assert_eq!(if_none_match.outcome, DavConditionalOutcome::NotModified);
    let mut response_headers = HeaderMap::new();
    if_none_match.apply_response_headers(StatusCode::NOT_MODIFIED, &mut response_headers);
    assert_eq!(response_headers.get(ETAG).expect("ETag"), "W/\"v1\"");
}

/// RFC 4918 §10.4.4 lets `If` compare entity tags weakly; a weak current tag matches the same
/// opaque value with or without the weakness prefix.
#[test]
fn webdav_if_weakly_matches_a_weak_current_entity_tag() {
    let resolver = FixedResolver(DavIfResourceState {
        etag: Some(DavEntityTag::weak("v1").expect("weak entity tag")),
        lock_tokens: Vec::new(),
    });
    for condition in [r#"(["v1"])"#, r#"([W/"v1"])"#] {
        let if_header = aster_forge_webdav::wire::headers::parse_if_header(&headers(
            HeaderName::from_static("if"),
            condition,
        ))
        .expect("If grammar")
        .expect("If header");
        let plan = plan_request(
            &resolver,
            &target("/file.txt"),
            Some(&if_header),
            DavMethod::Get,
            &HeaderMap::new(),
            mapped(Some("v1")),
        )
        .expect("a weak current tag matches by weak comparison");
        assert_eq!(plan.outcome, DavConditionalOutcome::Proceed);
    }
}

#[test]
fn opaque_backend_etags_with_weak_marker_text_remain_opaque() {
    let resource = mapped(Some("W/backend-value"));
    let plan = plan_http_conditionals(
        DavMethod::Get,
        &headers(IF_MATCH, "\"W/backend-value\""),
        resource,
    )
    .expect("opaque backend ETag");
    assert_eq!(plan.outcome, DavConditionalOutcome::Proceed);

    let mut response_headers = HeaderMap::new();
    plan.apply_response_headers(StatusCode::OK, &mut response_headers);
    assert_eq!(
        response_headers.get(ETAG).expect("ETag"),
        "\"W/backend-value\""
    );
}

#[test]
fn invalid_etag_lists_are_stable_bad_requests_and_obs_text_is_preserved() {
    for (name, value) in [(IF_MATCH, "bare-etag"), (IF_NONE_MATCH, "*, \"v1\"")] {
        let error =
            plan_http_conditionals(DavMethod::Get, &headers(name, value), mapped(Some("v1")))
                .expect_err("malformed request header");
        assert!(matches!(
            error,
            DavConditionalPlanError::Protocol(error)
                if error.kind() == DavProtocolErrorKind::BadRequest
        ));
    }

    let mut obs_text = HeaderMap::new();
    obs_text.insert(
        IF_MATCH,
        HeaderValue::from_bytes(&[b'"', 0xff, b'"']).expect("obs-text entity-tag"),
    );
    assert_eq!(
        plan_http_conditionals(DavMethod::Get, &obs_text, mapped(Some("v1")))
            .expect("RFC 9110 entity-tag allows obs-text")
            .outcome,
        DavConditionalOutcome::PreconditionFailed
    );

    let mut malformed_bytes = HeaderMap::new();
    malformed_bytes.insert(
        IF_MATCH,
        HeaderValue::from_bytes(&[0xff]).expect("opaque header value"),
    );
    assert!(matches!(
        plan_http_conditionals(DavMethod::Get, &malformed_bytes, mapped(Some("v1"))),
        Err(DavConditionalPlanError::Protocol(error))
            if error.kind() == DavProtocolErrorKind::BadRequest
    ));
}

#[test]
fn response_validator_contract_covers_success_and_conditional_statuses() {
    let plan = plan_http_conditionals(DavMethod::Get, &HeaderMap::new(), mapped(Some("v1")))
        .expect("conditional plan");
    for status in [
        StatusCode::OK,
        StatusCode::PARTIAL_CONTENT,
        StatusCode::NOT_MODIFIED,
        StatusCode::PRECONDITION_FAILED,
        StatusCode::RANGE_NOT_SATISFIABLE,
    ] {
        let mut response_headers = HeaderMap::new();
        plan.apply_response_headers(status, &mut response_headers);
        assert_eq!(response_headers.get(ETAG).expect("ETag"), "\"v1\"");
        assert_eq!(
            response_headers.get(LAST_MODIFIED).expect("Last-Modified"),
            "Sat, 24 Jan 1970 03:33:20 GMT"
        );
    }

    let mut created_headers = HeaderMap::new();
    plan.apply_response_headers(StatusCode::CREATED, &mut created_headers);
    assert!(created_headers.is_empty());
}

/// A target that holds only its path.
struct PathTarget(DavPath);

impl DavTarget for PathTarget {
    fn path(&self) -> &DavPath {
        &self.0
    }
}

fn target(path: &str) -> PathTarget {
    PathTarget(DavPath::new(path).expect("path"))
}

/// Plans the conditionals of a `method` request to `target` whose `If` header is `if_header`.
fn plan_request<R: DavIfStateResolver<Target = PathTarget>>(
    resolver: &R,
    target: &PathTarget,
    if_header: Option<&IfHeader>,
    method: DavMethod,
    headers: &HeaderMap,
    resource: DavConditionalResource<'_>,
) -> Result<DavConditionalPlan, DavConditionalEvaluationError> {
    let origin = "https://dav.example"
        .parse::<DavRequestOrigin>()
        .expect("origin");
    let uri: http::Uri = format!("/webdav{}", target.path().as_str())
        .parse()
        .expect("request URI");
    let request_target =
        DavRequestHead::parse_target(&uri, "/webdav", &origin).expect("request target");
    let mut head = DavRequestHead::parse_known_method(
        DavMethod::Get,
        &request_target,
        &HeaderMap::new(),
        aster_forge_webdav::wire::headers::DavPropfindDepthPolicy::AllowInfinity,
    )
    .expect("request head");
    head.method = method;
    head.if_header = if_header.cloned();
    futures::executor::block_on(async {
        let target = resolver
            .resolve(head.target())
            .await
            .expect("these resolvers resolve every path");
        let request = DavRequestResource::bind(&head, target).expect("the request's own path");
        plan_conditionals(resolver, &request, "/webdav", headers, resource).await
    })
}

struct FixedResolver(DavIfResourceState);

impl DavResolve for FixedResolver {
    type Target = PathTarget;

    fn resolve(
        &self,
        path: &DavPath,
    ) -> impl Future<Output = Result<PathTarget, DavResolveError>> + Send {
        std::future::ready(Ok(PathTarget(path.clone())))
    }
}

impl DavIfStateResolver for FixedResolver {
    fn resolve_if_state(
        &self,
        _target: &PathTarget,
    ) -> impl Future<Output = Result<DavIfResourceState, DavBackendError>> + Send {
        std::future::ready(Ok(self.0.clone()))
    }
}

struct FailingResolver;

impl DavResolve for FailingResolver {
    type Target = PathTarget;

    fn resolve(
        &self,
        path: &DavPath,
    ) -> impl Future<Output = Result<PathTarget, DavResolveError>> + Send {
        std::future::ready(Ok(PathTarget(path.clone())))
    }
}

impl DavIfStateResolver for FailingResolver {
    fn resolve_if_state(
        &self,
        _target: &PathTarget,
    ) -> impl Future<Output = Result<DavIfResourceState, DavBackendError>> + Send {
        std::future::ready({
            Err(DavBackendError::new(
                aster_forge_webdav::ports::backend::DavBackendErrorKind::Internal,
            ))
        })
    }
}

#[test]
fn webdav_if_runs_before_http_conditionals_through_the_combined_entrypoint() {
    let if_header = aster_forge_webdav::wire::headers::parse_if_header(&headers(
        HeaderName::from_static("if"),
        "([\"required\"])",
    ))
    .expect("If grammar")
    .expect("If header");
    let request_target = target("/file.txt");
    let invalid_http = headers(IF_MATCH, "bare-etag");

    let failing_resolver = FixedResolver(DavIfResourceState {
        etag: Some(DavEntityTag::new("different").expect("entity tag")),
        lock_tokens: Vec::new(),
    });
    let error = plan_request(
        &failing_resolver,
        &request_target,
        Some(&if_header),
        DavMethod::Put,
        &invalid_http,
        mapped(Some("required")),
    )
    .expect_err("WebDAV If should fail first");
    assert!(matches!(
        &error,
        DavConditionalEvaluationError::Protocol(error)
            if error.kind() == DavProtocolErrorKind::PreconditionFailed
    ));
    let response = match &error {
        DavConditionalEvaluationError::Protocol(error) => protocol_error_response(error),
        _ => panic!("expected protocol precondition failure"),
    };
    assert_eq!(response.status, StatusCode::PRECONDITION_FAILED);
    assert_eq!(response.headers.get("Cache-Control").unwrap(), "no-store");

    let passing_resolver = FixedResolver(DavIfResourceState {
        etag: Some(DavEntityTag::new("required").expect("entity tag")),
        lock_tokens: Vec::new(),
    });
    let error = plan_request(
        &passing_resolver,
        &request_target,
        Some(&if_header),
        DavMethod::Put,
        &invalid_http,
        mapped(Some("required")),
    )
    .expect_err("HTTP condition should run after WebDAV If passes");
    assert!(matches!(
        error,
        DavConditionalEvaluationError::Protocol(error)
            if error.kind() == DavProtocolErrorKind::BadRequest
    ));
}

#[test]
fn combined_entrypoint_preserves_backend_errors() {
    let if_header = aster_forge_webdav::wire::headers::parse_if_header(&headers(
        HeaderName::from_static("if"),
        "([\"required\"])",
    ))
    .expect("If grammar")
    .expect("If header");
    let error = plan_request(
        &FailingResolver,
        &target("/file.txt"),
        Some(&if_header),
        DavMethod::Put,
        &HeaderMap::new(),
        mapped(Some("required")),
    )
    .expect_err("backend failure should remain classified");
    assert!(matches!(
        error,
        DavConditionalEvaluationError::Backend(DavBackendError {
            kind: aster_forge_webdav::ports::backend::DavBackendErrorKind::Internal
        })
    ));
}

#[test]
fn tagged_webdav_if_and_request_target_http_conditions_keep_separate_scopes() {
    let if_header = aster_forge_webdav::wire::headers::parse_if_header(&headers(
        HeaderName::from_static("if"),
        "</webdav/destination.txt> ([\"destination\"])",
    ))
    .expect("If grammar")
    .expect("If header");
    let request_target = target("/source.txt");
    let resolver = FixedResolver(DavIfResourceState {
        etag: Some(DavEntityTag::new("destination").expect("entity tag")),
        lock_tokens: Vec::new(),
    });

    let plan = plan_request(
        &resolver,
        &request_target,
        Some(&if_header),
        DavMethod::Copy,
        &headers(IF_MATCH, "\"source\""),
        mapped(Some("source")),
    )
    .expect("tagged destination and request target both match");
    assert_eq!(plan.outcome, DavConditionalOutcome::Proceed);

    let plan = plan_request(
        &resolver,
        &request_target,
        Some(&if_header),
        DavMethod::Copy,
        &headers(IF_MATCH, "\"other-source\""),
        mapped(Some("source")),
    )
    .expect("HTTP condition is evaluated against the request target");
    assert_eq!(plan.outcome, DavConditionalOutcome::PreconditionFailed);
}
