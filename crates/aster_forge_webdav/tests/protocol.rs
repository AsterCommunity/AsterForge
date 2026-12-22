//! Contract tests for protocol methods: request headers, preconditions, and method dispatch tables.

#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use std::collections::HashMap;
use std::sync::Mutex;

use aster_forge_webdav::{
    path::{DavPath, DavPathError, child_relative_path, href_for_relative, parent_relative_path},
    ports::backend::{
        DavBackendError, DavBackendErrorKind, DavIfResourceState, DavIfStateResolver,
        DavRequestResource, DavResolve, DavResolveError, DavResourceKind, DavTarget,
    },
    wire::headers::{
        DavIfEvaluationError, DavOverwrite, DavPropfindDepthPolicy, DavProtocolErrorKind, Depth,
        IfConditionSense, IfHeader, IfStateCondition, destination_relative_path, enforce_if_header,
        parse_copy_depth, parse_delete_depth, parse_if_header, parse_move_depth, parse_overwrite,
        parse_propfind_depth,
    },
    wire::request::{DavMethod, DavRequestHead, DavRequestOrigin},
    wire::response::{DavResponseBody, protocol_error_response},
};
use http::header::{HeaderMap, HeaderName, HeaderValue};
use http::{Method, StatusCode, Uri};

fn origin(text: &str) -> DavRequestOrigin {
    text.parse().expect("origin")
}

fn headers(name: &'static str, value: &'static str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        HeaderName::from_bytes(name.as_bytes()).expect("test header name should be valid"),
        HeaderValue::from_static(value),
    );
    headers
}

fn parsed_if(value: &'static str) -> IfHeader {
    parse_if_header(&headers("If", value))
        .expect("If header should parse")
        .expect("If header should exist")
}

/// A target that holds only its path.
struct PathTarget(DavPath);

impl DavTarget for PathTarget {
    fn path(&self) -> &DavPath {
        &self.0
    }
}

/// A request head for `path`, parsed as a transport does.
fn request_target(path: &str) -> DavRequestHead {
    let origin = "https://dav.example"
        .parse::<DavRequestOrigin>()
        .expect("origin");
    let uri: Uri = format!("/webdav{path}").parse().expect("request URI");
    let target = DavRequestHead::parse_target(&uri, "/webdav", &origin).expect("request target");
    DavRequestHead::parse_known_method(
        DavMethod::Put,
        &target,
        &HeaderMap::new(),
        aster_forge_webdav::wire::headers::DavPropfindDepthPolicy::AllowInfinity,
    )
    .expect("request head")
}

/// Evaluates `if_header` as the `If` header of the request `head`.
fn evaluate(
    resolver: &MockIfStateResolver,
    head: &DavRequestHead,
    if_header: Option<&IfHeader>,
) -> Result<(), DavIfEvaluationError> {
    let mut head = head.clone();
    head.if_header = if_header.cloned();
    futures::executor::block_on(async {
        let target = resolver
            .resolve(head.target())
            .await
            .map_err(DavBackendError::from)?;
        let resource = DavRequestResource::bind(&head, target).expect("the request's own path");
        enforce_if_header(resolver, &resource, "/webdav").await
    })
}

#[derive(Default)]
struct MockIfStateResolver {
    states: HashMap<String, DavIfResourceState>,
    fail_path: Option<String>,
    calls: Mutex<Vec<String>>,
}

impl DavResolve for MockIfStateResolver {
    type Target = PathTarget;

    fn resolve(
        &self,
        path: &DavPath,
    ) -> impl Future<Output = Result<PathTarget, DavResolveError>> + Send {
        std::future::ready(Ok(PathTarget(path.clone())))
    }
}

impl DavIfStateResolver for MockIfStateResolver {
    fn resolve_if_state(
        &self,
        target: &PathTarget,
    ) -> impl Future<Output = Result<DavIfResourceState, DavBackendError>> + Send {
        std::future::ready('port: {
            let path = target.path();
            self.calls
                .lock()
                .expect("call log lock should not be poisoned")
                .push(path.as_str().to_string());
            if self.fail_path.as_deref() == Some(path.as_str()) {
                break 'port Err(DavBackendError::new(DavBackendErrorKind::Internal));
            }
            Ok(self.states.get(path.as_str()).cloned().unwrap_or_default())
        })
    }
}

#[test]
fn dav_path_canonicalizes_dot_segments_and_rejects_escape() {
    let path = DavPath::new("/projects/./docs/reports/../q1.txt")
        .expect("internal dot segments should normalize");
    assert_eq!(path.as_str(), "/projects/docs/q1.txt");

    let collection = DavPath::new("/projects/docs/reports/%2e%2e")
        .expect("encoded internal parent should normalize");
    assert_eq!(collection.as_str(), "/projects/docs/");
    assert!(collection.is_collection());

    assert!(matches!(
        DavPath::new("/%2e%2e/secret.txt"),
        Err(DavPathError::PathEscape)
    ));
    assert!(matches!(
        DavPath::new("/bad%FFname"),
        Err(DavPathError::InvalidEncoding)
    ));
}

#[test]
fn dav_path_rejects_percent_encoded_path_separators_before_decoding() {
    for path in [
        "/folder%2Fchild",
        "/folder%2fchild",
        "/folder%5Cchild",
        "/folder%5cchild",
    ] {
        assert_eq!(DavPath::new(path), Err(DavPathError::InvalidEncoding));
    }

    assert_eq!(
        DavPath::new("/folder%252Fchild")
            .expect("a once-decoded literal percent sequence should remain one segment")
            .as_str(),
        "/folder%2Fchild"
    );
}

#[test]
fn dav_path_preserves_collection_aliases_and_internal_parent_segments() {
    for value in [
        "/projects/docs/.",
        "/projects/docs/reports/..",
        "/projects/docs/reports/%2e%2e",
    ] {
        let path = DavPath::new(value).expect("collection alias should normalize");
        assert_eq!(path.as_str(), "/projects/docs/");
        assert!(path.is_collection());
    }

    let path = DavPath::new("/projects/docs/%2e%2e/manuals/file.txt")
        .expect("internal encoded parent should normalize");
    assert_eq!(path.as_str(), "/projects/manuals/file.txt");
}

#[test]
fn dav_path_rejects_every_root_escape_shape() {
    for value in [
        "/../secret.txt",
        "/projects/../../secret.txt",
        "/%2e%2e/secret.txt",
    ] {
        assert!(matches!(DavPath::new(value), Err(DavPathError::PathEscape)));
    }
}

#[test]
fn dav_path_canonical_transformations_preserve_literal_percent_names() {
    let nested = DavPath::new("/names/%252F/child.txt")
        .expect("encoded request input should decode exactly once");
    assert_eq!(nested.as_str(), "/names/%2F/child.txt");
    assert_eq!(
        nested.parent().as_ref().map(DavPath::as_str),
        Some("/names/%2F/")
    );

    let root = DavPath::root();
    assert_eq!(root.parent(), None);
    assert_eq!(
        DavPath::new("/file.txt").expect("root child path").parent(),
        Some(DavPath::root())
    );

    for (name, expected) in [
        (b"%".as_slice(), "/names/%"),
        (b"%FF".as_slice(), "/names/%FF"),
        (b"%2F".as_slice(), "/names/%2F"),
        (b"%5C".as_slice(), "/names/%5C"),
        (b"%2E%2E".as_slice(), "/names/%2E%2E"),
    ] {
        let child = DavPath::new("/names/")
            .expect("canonical parent")
            .join_child(name, DavResourceKind::File)
            .expect("literal percent child");
        assert_eq!(child.as_str(), expected);
    }

    let collection = DavPath::new("/names/")
        .expect("canonical parent")
        .join_child(b"%2F", DavResourceKind::Collection)
        .expect("literal percent collection");
    assert_eq!(collection.as_str(), "/names/%2F/");
    assert!(collection.is_collection());

    for invalid in [b"".as_slice(), b".".as_slice(), b"..".as_slice()] {
        assert_eq!(
            root.join_child(invalid, DavResourceKind::File),
            Err(DavPathError::InvalidChildName)
        );
    }
}

#[test]
fn href_and_relative_path_helpers_preserve_collection_semantics() {
    assert_eq!(
        href_for_relative("/webdav", "/folder/file name%2B.txt"),
        "/webdav/folder/file%20name%252B.txt"
    );
    assert_eq!(
        child_relative_path("/folder/", b"child", DavResourceKind::Collection)
            .expect("valid child name"),
        "/folder/child/"
    );
    assert_eq!(
        child_relative_path("/folder/", b"bad/name", DavResourceKind::File),
        Err(DavPathError::InvalidChildName)
    );
    assert_eq!(
        child_relative_path("/folder/", b"bad\\name", DavResourceKind::File),
        Err(DavPathError::InvalidChildName)
    );
    assert_eq!(
        child_relative_path("/folder/", b"..", DavResourceKind::File),
        Err(DavPathError::InvalidChildName)
    );
    assert_eq!(
        child_relative_path("/folder/", b"bad\xffname", DavResourceKind::File),
        Err(DavPathError::InvalidEncoding)
    );
    assert_eq!(
        parent_relative_path("/folder/child/"),
        Some("/folder/".to_string())
    );
    assert_eq!(parent_relative_path("/file.txt"), Some("/".to_string()));
    assert_eq!(parent_relative_path("/"), None);
}

#[test]
fn method_parser_recognizes_webdav_extensions() {
    assert_eq!(DavMethod::from_method(&Method::GET), Some(DavMethod::Get));
    assert_eq!(
        DavMethod::from_method(&Method::from_bytes(b"PROPFIND").expect("valid method")),
        Some(DavMethod::Propfind)
    );
    assert_eq!(
        DavMethod::from_method(&Method::PATCH),
        Some(DavMethod::Patch)
    );
    assert_eq!(
        DavMethod::Patch.operation(),
        aster_forge_webdav::observe::DavOperation::Patch
    );
}

#[test]
fn advertised_methods_are_exactly_the_methods_recognized_by_the_protocol_layer() {
    assert_eq!(DavMethod::ALL.len(), 33);
    for method in DavMethod::ALL {
        assert_eq!(DavMethod::from_name(method.as_str()), Some(method));
    }
}

#[test]
fn depth_rules_remain_method_specific() {
    let allow = DavPropfindDepthPolicy::AllowInfinity;
    let finite = DavPropfindDepthPolicy::FiniteOnly;
    assert_eq!(
        parse_propfind_depth(&HeaderMap::new(), allow).expect("default depth when allowed"),
        Depth::Infinity
    );
    assert_eq!(
        parse_propfind_depth(&headers("Depth", "1"), finite).expect("finite depth"),
        Depth::One
    );
    for request_headers in [HeaderMap::new(), headers("Depth", "infinity")] {
        let refused = parse_propfind_depth(&request_headers, finite)
            .expect_err("finite-only refuses infinity and an absent Depth");
        assert_eq!(refused.kind(), DavProtocolErrorKind::PropfindFiniteDepth);
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        let response = protocol_error_response(&refused);
        assert_eq!(response.status, StatusCode::FORBIDDEN);
        let DavResponseBody::Bytes(body) = response.body else {
            panic!("finite-depth response carries the XML precondition element");
        };
        assert!(
            String::from_utf8_lossy(&body).contains("propfind-finite-depth"),
            "{}",
            String::from_utf8_lossy(&body)
        );
    }
    assert_eq!(
        parse_copy_depth(&headers("Depth", "0")).expect("copy depth zero"),
        Depth::Zero
    );
    assert!(parse_copy_depth(&headers("Depth", "1")).is_err());
    assert_eq!(
        parse_move_depth(&headers("Depth", "0")).expect("move depth"),
        Depth::Zero
    );
    assert_eq!(
        parse_delete_depth(&headers("Depth", "0")).expect("delete depth zero"),
        Depth::Zero
    );
    assert!(parse_delete_depth(&headers("Depth", "1")).is_err());
}

#[test]
fn depth_values_are_case_insensitive_but_not_whitespace_tolerant() {
    let allow = DavPropfindDepthPolicy::AllowInfinity;
    let finite = DavPropfindDepthPolicy::FiniteOnly;
    assert_eq!(
        parse_propfind_depth(&headers("Depth", "Infinity"), allow).expect("case-insensitive depth"),
        Depth::Infinity
    );
    for invalid in [headers("Depth", ""), headers("Depth", " infinity ")] {
        let error = parse_propfind_depth(&invalid, finite).expect_err("malformed Depth");
        assert_eq!(
            error.kind(),
            DavProtocolErrorKind::BadRequest,
            "malformed Depth must not be reported as a policy refusal"
        );
    }

    let mut non_utf8 = HeaderMap::new();
    non_utf8.insert(
        HeaderName::from_static("depth"),
        HeaderValue::from_bytes(&[0xff]).expect("test header value"),
    );
    let error = parse_propfind_depth(&non_utf8, finite).expect_err("non-UTF-8 Depth");
    assert_eq!(error.kind(), DavProtocolErrorKind::BadRequest);
}

#[test]
fn destination_is_same_origin_and_mount_scoped() {
    let relative = destination_relative_path(
        &headers("Destination", "/webdav/folder/file%20name.txt"),
        "/webdav",
        &origin("https://dav.example"),
    )
    .expect("relative destination under mount should parse");
    assert_eq!(relative.relative, "/folder/file name.txt");

    let absolute = destination_relative_path(
        &headers(
            "Destination",
            "HTTPS://DAV.EXAMPLE/webdav/folder/file%20name.txt",
        ),
        "/webdav",
        &origin("https://dav.example"),
    )
    .expect("matching absolute destination should parse");
    assert_eq!(absolute.path.as_str(), "/folder/file name.txt");

    destination_relative_path(
        &headers("Destination", "https://dav.example:443/webdav/file.txt"),
        "/webdav",
        &origin("https://dav.example"),
    )
    .expect("the default HTTPS port should not change the origin");
    destination_relative_path(
        &headers("Destination", "https://user@dav.example/webdav/file.txt"),
        "/webdav",
        &origin("https://dav.example"),
    )
    .expect_err("userinfo in an HTTP URI must be rejected");
    destination_relative_path(
        &headers("Destination", "http://dav.example/webdav/file.txt"),
        "/webdav",
        &origin("http://dav.example:80"),
    )
    .expect("an omitted HTTP port should match explicit port 80");

    for destination in [
        "https://dav.example:444/webdav/file.txt",
        "https://dav.example/webdav/file.txt",
    ] {
        let server = if destination.contains(":444") {
            "https://dav.example"
        } else {
            "https://dav.example:444"
        };
        destination_relative_path(
            &headers("Destination", destination),
            "/webdav",
            &origin(server),
        )
        .expect_err("a non-default port must remain part of the origin");
    }

    let cross_origin = destination_relative_path(
        &headers("Destination", "https://other.example/webdav/file.txt"),
        "/webdav",
        &origin("https://dav.example"),
    )
    .expect_err("cross-origin destination should fail");
    assert_eq!(
        cross_origin.message(),
        "Destination must stay on this WebDAV server"
    );

    let outside = destination_relative_path(
        &headers("Destination", "/webdavish/file.txt"),
        "/webdav",
        &origin("https://dav.example"),
    )
    .expect_err("outside mount destination should fail");
    assert_eq!(
        outside.message(),
        "Destination must stay under WebDAV prefix"
    );
}

#[test]
fn destination_reports_stable_missing_and_malformed_errors() {
    let missing = destination_relative_path(
        &HeaderMap::new(),
        "/webdav",
        &"https://dav.example"
            .parse::<DavRequestOrigin>()
            .expect("origin"),
    )
    .expect_err("missing destination should fail");
    assert_eq!(missing.message(), "Missing Destination header");

    let malformed = destination_relative_path(
        &headers("Destination", "not-an-absolute-path"),
        "/webdav",
        &origin("https://dav.example"),
    )
    .expect_err("relative reference should fail");
    assert_eq!(malformed.message(), "Invalid Destination header");
}

#[test]
fn if_header_preserves_tagged_groups_not_and_etags() {
    let parsed = parse_if_header(&headers(
        "If",
        r#"</webdav/a.txt> (<urn:uuid:a> ["etag-a"]) </webdav/b.txt> (Not <urn:uuid:b>)"#,
    ))
    .expect("If header should parse")
    .expect("If header should exist");

    assert_eq!(parsed.groups.len(), 2);
    assert_eq!(
        parsed.groups[0].tagged_path.as_deref(),
        Some("/webdav/a.txt")
    );
    assert_eq!(
        parsed.groups[1].lists[0].conditions,
        [IfStateCondition::Token {
            value: "urn:uuid:b".to_string(),
            sense: IfConditionSense::Not,
        }]
    );
}

#[test]
fn if_header_rejects_ambiguous_or_empty_grammar() {
    for value in [
        "()",
        r"(Notified <urn:uuid:one>)",
        r"(<urn:uuid:one>) </webdav/file.txt> (<urn:uuid:two>)",
        r"</webdav/current.txt> (<urn:uuid:current>",
    ] {
        assert!(parse_if_header(&headers("If", value)).is_err());
    }
}

/// The tagged group count is bounded even when the transport accepts a huge header value.
#[test]
fn if_header_bounds_tagged_group_count() {
    let group = "</webdav/a.txt> (<urn:uuid:a>) ";
    let mut value = String::new();
    for _ in 0..1_024 {
        value.push_str(group);
    }
    let mut map = HeaderMap::new();
    map.insert(
        HeaderName::from_static("if"),
        HeaderValue::from_str(&value).expect("ASCII header value"),
    );
    let parsed = parse_if_header(&map)
        .expect("a group count at the cap is accepted")
        .expect("If header");
    assert_eq!(parsed.groups.len(), 1_024);

    value.push_str(group);
    map.insert(
        HeaderName::from_static("if"),
        HeaderValue::from_str(&value).expect("ASCII header value"),
    );
    let error = parse_if_header(&map).expect_err("one group past the cap is refused");
    assert_eq!(error.kind(), DavProtocolErrorKind::BadRequest);
}

#[test]
fn if_header_etag_conditions_scan_to_the_closing_quote() {
    // RFC 9110 §8.8.3: etagc is every visible character except DQUOTE, so `]` is a value
    // character; RFC 4918 §10.4.2 makes the condition "[" entity-tag "]". Splitting at the
    // first `]` truncated the condition and 400ed every conditional request for a resource
    // whose tag held one (#907).
    let parsed = parsed_if(r#"(["abc]def"])"#);
    assert_eq!(
        parsed.groups[0].lists[0].conditions,
        [IfStateCondition::Etag {
            value: r#""abc]def""#.to_string(),
            sense: IfConditionSense::Matches,
        }]
    );

    let lone_bracket = parsed_if(r#"(["]"])"#);
    assert_eq!(
        lone_bracket.groups[0].lists[0].conditions,
        [IfStateCondition::Etag {
            value: r#""]""#.to_string(),
            sense: IfConditionSense::Matches,
        }]
    );
}

#[test]
fn if_header_etag_conditions_keep_their_evaluation_across_a_bracket() {
    let target = request_target("/current.txt");
    let resolver = MockIfStateResolver {
        states: HashMap::from([(
            "/current.txt".to_string(),
            DavIfResourceState {
                etag: Some(
                    aster_forge_webdav::ports::backend::DavEntityTag::new("abc]def")
                        .expect("entity tag"),
                ),
                lock_tokens: vec![],
            },
        )]),
        ..MockIfStateResolver::default()
    };
    let matching = parsed_if(r#"(["abc]def"])"#);
    evaluate(&resolver, &target, Some(&matching))
        .expect("the tag with a `]` should match its own resource");

    let mismatched = parsed_if(r#"(["abc]other"])"#);
    let error = evaluate(&resolver, &target, Some(&mismatched))
        .expect_err("a different tag still fails the precondition");
    assert!(matches!(
        error,
        DavIfEvaluationError::Protocol(error)
            if error.kind() == DavProtocolErrorKind::PreconditionFailed
    ));
}

#[test]
fn if_header_etag_conditions_accept_the_weak_prefix() {
    // RFC 4918 §10.4.2 + RFC 9110 §8.8.3: the condition's entity-tag may carry the weak
    // `W/` prefix (`%s"W/"`, case-sensitive). The value keeps the prefix and the quotes, and
    // the evaluator compares it with the weak comparison function (#917).
    let parsed = parsed_if(r#"([W/"v1"])"#);
    assert_eq!(
        parsed.groups[0].lists[0].conditions,
        [IfStateCondition::Etag {
            value: r#"W/"v1""#.to_string(),
            sense: IfConditionSense::Matches,
        }]
    );
    assert!(
        parse_if_header(&headers("If", r#"([w/"v1"])"#)).is_err(),
        "the weak prefix is case-sensitive"
    );
}

#[test]
fn if_evaluator_weakly_matches_a_weak_condition_to_its_resource() {
    let target = request_target("/current.txt");
    let resolver = MockIfStateResolver {
        states: HashMap::from([(
            "/current.txt".to_string(),
            DavIfResourceState {
                etag: Some(
                    aster_forge_webdav::ports::backend::DavEntityTag::new("v1")
                        .expect("entity tag"),
                ),
                lock_tokens: vec![],
            },
        )]),
        ..MockIfStateResolver::default()
    };
    let matching = parsed_if(r#"([W/"v1"])"#);
    evaluate(&resolver, &target, Some(&matching))
        .expect("a weak condition matches the strong resource tag with the same opaque value");

    let mismatched = parsed_if(r#"([W/"other"])"#);
    let error = evaluate(&resolver, &target, Some(&mismatched))
        .expect_err("a different tag still fails the precondition");
    assert!(matches!(
        error,
        DavIfEvaluationError::Protocol(error)
            if error.kind() == DavProtocolErrorKind::PreconditionFailed
    ));
}

#[test]
fn if_header_etag_conditions_reject_non_condition_shapes() {
    // RFC 4918 §10.4.2: the condition is "[" entity-tag "]". An unquoted name was tolerated
    // before and could only ever fail to match silently; a 400 at the parse is the honest
    // answer for a shape that is not a condition.
    for value in [r"([abc])", r#"(["abc]"#, r#"(["v1""#] {
        assert!(
            parse_if_header(&headers("If", value)).is_err(),
            "{value} is not an entity-tag condition"
        );
    }
}

#[test]
fn if_header_accepts_case_insensitive_not_and_groups_tagged_lists() {
    let parsed = parse_if_header(&headers(
        "If",
        r"</webdav/a.txt> (<urn:uuid:a1>) (<urn:uuid:a2>) </webdav/b.txt> (nOt <urn:uuid:b>)",
    ))
    .expect("If header should parse")
    .expect("If header should exist");

    assert_eq!(parsed.groups.len(), 2);
    assert_eq!(parsed.groups[0].lists.len(), 2);
    assert_eq!(
        parsed.groups[1].lists[0].conditions,
        [IfStateCondition::Token {
            value: "urn:uuid:b".to_string(),
            sense: IfConditionSense::Not,
        }]
    );
}

#[test]
fn if_evaluator_uses_or_between_lists_and_and_inside_each_list() {
    let target = request_target("/current.txt");
    let resolver = MockIfStateResolver {
        states: HashMap::from([(
            "/current.txt".to_string(),
            DavIfResourceState {
                etag: Some(
                    aster_forge_webdav::ports::backend::DavEntityTag::new("etag-1")
                        .expect("entity tag"),
                ),
                lock_tokens: vec!["urn:uuid:one".to_string()],
            },
        )]),
        ..MockIfStateResolver::default()
    };
    let matching =
        parsed_if(r#"(<urn:uuid:missing>) (<urn:uuid:one> ["etag-1"] Not <urn:uuid:other>)"#);
    evaluate(&resolver, &target, Some(&matching))
        .expect("one complete state list should satisfy the header");

    let mismatched = parsed_if(r#"(<urn:uuid:one> ["other"])"#);
    let error = evaluate(&resolver, &target, Some(&mismatched))
        .expect_err("every condition in one list must match");
    assert!(matches!(
        error,
        DavIfEvaluationError::Protocol(error)
            if error.kind() == DavProtocolErrorKind::PreconditionFailed
    ));
}

#[test]
fn if_evaluator_uses_or_between_tagged_resource_groups() {
    let target = request_target("/request.txt");
    let resolver = MockIfStateResolver {
        states: HashMap::from([
            (
                "/a.txt".to_string(),
                DavIfResourceState {
                    etag: None,
                    lock_tokens: vec!["urn:uuid:a".to_string()],
                },
            ),
            (
                "/b.txt".to_string(),
                DavIfResourceState {
                    etag: None,
                    lock_tokens: vec!["urn:uuid:b".to_string()],
                },
            ),
        ]),
        ..MockIfStateResolver::default()
    };
    let matching = parsed_if(r"</webdav/a.txt> (<urn:uuid:a>) </webdav/b.txt> (<urn:uuid:b>)");
    evaluate(&resolver, &target, Some(&matching)).expect("all tagged resource groups match");

    let partially_matching =
        parsed_if(r"</webdav/a.txt> (<urn:uuid:a>) </webdav/b.txt> (<urn:uuid:wrong>)");
    evaluate(&resolver, &target, Some(&partially_matching))
        .expect("one matching tagged-list production satisfies the complete If header");

    let mismatched =
        parsed_if(r"</webdav/a.txt> (<urn:uuid:wrong-a>) </webdav/b.txt> (<urn:uuid:wrong-b>)");
    let error = evaluate(&resolver, &target, Some(&mismatched));
    assert!(matches!(
        error,
        Err(DavIfEvaluationError::Protocol(error))
            if error.kind() == DavProtocolErrorKind::PreconditionFailed
    ));
}

#[test]
fn if_evaluator_scopes_tagged_uris_before_calling_the_product_resolver() {
    let target = request_target("/request.txt");
    let resolver = MockIfStateResolver::default();
    let outside_origin = parsed_if(r"<https://other.example/webdav/a.txt> (Not <urn:x>)");
    evaluate(&resolver, &target, Some(&outside_origin))
        .expect("negated state should match an out-of-scope resource");
    assert!(resolver.calls.lock().expect("call log lock").is_empty());

    let decoded = parsed_if(r"</webdav/current%20file.txt> (Not <urn:x>)");
    evaluate(&resolver, &target, Some(&decoded))
        .expect("mount-scoped percent-encoded path should resolve");
    assert_eq!(
        resolver.calls.lock().expect("call log lock").as_slice(),
        ["/current file.txt"]
    );
}

#[test]
fn if_evaluator_separates_protocol_and_backend_failures() {
    let target = request_target("/request.txt");
    let invalid = parsed_if(r"<https:/broken> (Not <urn:x>)");
    let resolver = MockIfStateResolver::default();
    let error = evaluate(&resolver, &target, Some(&invalid));
    assert!(matches!(
        error,
        Err(DavIfEvaluationError::Protocol(error))
            if error.kind() == DavProtocolErrorKind::BadRequest
    ));

    let resolver = MockIfStateResolver {
        fail_path: Some("/request.txt".to_string()),
        ..MockIfStateResolver::default()
    };
    let header = parsed_if(r"(Not <urn:x>)");
    let error = evaluate(&resolver, &target, Some(&header));
    assert!(matches!(
        error,
        Err(DavIfEvaluationError::Backend(error))
            if error.kind == DavBackendErrorKind::Internal
    ));
}

/// RFC 4918 §10.6: `Overwrite` is `T` or `F`, and an absent header means `T`.
#[test]
fn rfc4918_10_6_overwrite_defaults_to_t() {
    assert_eq!(
        parse_overwrite(&HeaderMap::new()).ok(),
        Some(DavOverwrite::Allowed)
    );
    for (value, expected) in [
        ("T", DavOverwrite::Allowed),
        ("t", DavOverwrite::Allowed),
        ("F", DavOverwrite::Forbidden),
        (" f ", DavOverwrite::Forbidden),
    ] {
        assert_eq!(
            parse_overwrite(&headers("Overwrite", value)).ok(),
            Some(expected),
            "{value}"
        );
    }
    assert_eq!(
        parse_overwrite(&headers("Overwrite", "yes")).map_err(|error| error.kind()),
        Err(DavProtocolErrorKind::BadRequest)
    );
}

#[test]
fn request_head_parses_method_specific_contract() {
    let method = DavMethod::from_method(
        &Method::from_bytes(b"COPY").expect("COPY should be a valid HTTP extension method"),
    )
    .expect("COPY should be supported");
    let uri: Uri = "/webdav/source.txt".parse().expect("valid request URI");
    let mut request_headers = headers("Destination", "/webdav/destination.txt");
    request_headers.insert("Depth", HeaderValue::from_static("0"));
    request_headers.insert("Overwrite", HeaderValue::from_static("F"));

    let origin = "https://dav.example"
        .parse::<DavRequestOrigin>()
        .expect("origin");
    let target = DavRequestHead::parse_target(&uri, "/webdav", &origin)
        .expect("COPY request target should parse");
    let request = DavRequestHead::parse_known_method(
        method,
        &target,
        &request_headers,
        aster_forge_webdav::wire::headers::DavPropfindDepthPolicy::AllowInfinity,
    )
    .expect("COPY request head should parse");

    assert_eq!(request.target().as_str(), "/source.txt");
    assert_eq!(request.origin.to_string(), "https://dav.example");
    assert_eq!(request.depth, Some(Depth::Zero));
    assert_eq!(request.overwrite, DavOverwrite::Forbidden);
    assert_eq!(
        request.destination.expect("destination").path.as_str(),
        "/destination.txt"
    );
}

/// A parsed head keeps only the headers Forge reads, so logging it never prints the client's
/// credentials.
#[test]
fn a_request_head_keeps_no_credentials() {
    let uri: Uri = "/webdav/a.txt".parse().expect("valid request URI");
    let origin = "https://dav.example"
        .parse::<DavRequestOrigin>()
        .expect("origin");
    let target = DavRequestHead::parse_target(&uri, "/webdav", &origin).expect("request target");
    let mut request_headers = headers("Authorization", "Basic c2VjcmV0");
    request_headers.insert("Cookie", HeaderValue::from_static("session=secret"));
    request_headers.insert("Timeout", HeaderValue::from_static("Second-60"));
    let head = DavRequestHead::parse_known_method(
        DavMethod::Lock,
        &target,
        &request_headers,
        aster_forge_webdav::wire::headers::DavPropfindDepthPolicy::AllowInfinity,
    )
    .expect("request head");
    let shown = format!("{head:?}");
    assert!(!shown.contains("c2VjcmV0"), "{shown}");
    assert!(!shown.contains("session=secret"), "{shown}");
    assert!(shown.contains("Second-60"), "{shown}");
}

#[test]
fn request_head_exercises_every_method_specific_depth_parser() {
    let uri: Uri = "/webdav/source".parse().expect("valid request URI");
    let origin = "https://dav.example"
        .parse::<DavRequestOrigin>()
        .expect("origin");
    let target = DavRequestHead::parse_target(&uri, "/webdav", &origin).expect("request target");

    for (method, depth, expected) in [
        (DavMethod::Propfind, "1", Depth::One),
        (DavMethod::Copy, "0", Depth::Zero),
        (DavMethod::Move, "infinity", Depth::Infinity),
        (DavMethod::Delete, "infinity", Depth::Infinity),
    ] {
        let mut request_headers = headers("Depth", depth);
        if matches!(method, DavMethod::Copy | DavMethod::Move) {
            request_headers.insert(
                "Destination",
                HeaderValue::from_static("/webdav/destination"),
            );
        }
        let request = DavRequestHead::parse_known_method(
            method,
            &target,
            &request_headers,
            aster_forge_webdav::wire::headers::DavPropfindDepthPolicy::AllowInfinity,
        )
        .unwrap_or_else(|error| panic!("{method:?} depth should parse: {error}"));
        assert_eq!(request.depth, Some(expected), "method {method:?}");
    }

    // RFC 4918 §9.10.2: "A server MUST ignore the Depth header on a LOCK refresh", and only the
    // body says whether a LOCK is one, so the head leaves a LOCK's Depth to the LOCK runner.
    let request = DavRequestHead::parse_known_method(
        DavMethod::Lock,
        &target,
        &headers("Depth", "1"),
        aster_forge_webdav::wire::headers::DavPropfindDepthPolicy::AllowInfinity,
    )
    .expect("a LOCK head parses whatever its Depth");
    assert_eq!(request.depth, None);
}

#[test]
fn request_head_rejects_targets_outside_the_mount() {
    let uri: Uri = "/webdavish/source.txt".parse().expect("valid request URI");
    let error = DavRequestHead::parse_target(
        &uri,
        "/webdav",
        &"https://dav.example"
            .parse::<DavRequestOrigin>()
            .expect("origin"),
    )
    .expect_err("lookalike mount prefix must be rejected");
    assert_eq!(
        error.message(),
        "Request target must stay under WebDAV prefix"
    );
}

#[test]
fn request_head_accepts_a_root_mount() {
    let uri: Uri = "/folder/source.txt".parse().expect("valid request URI");
    let target = DavRequestHead::parse_target(
        &uri,
        "/",
        &"https://dav.example"
            .parse::<DavRequestOrigin>()
            .expect("origin"),
    )
    .expect("root-mounted WebDAV should accept descendant paths");
    let request = DavRequestHead::parse_known_method(
        DavMethod::Get,
        &target,
        &HeaderMap::new(),
        aster_forge_webdav::wire::headers::DavPropfindDepthPolicy::AllowInfinity,
    )
    .expect("root-mounted WebDAV should accept descendant paths");
    assert_eq!(request.target().as_str(), "/folder/source.txt");
}

#[test]
fn request_target_mount_boundary_is_reused_for_destination_validation() {
    let uri: Uri = "/webdav/source.txt".parse().expect("valid request URI");
    let origin = "https://dav.example"
        .parse::<DavRequestOrigin>()
        .expect("origin");
    let target = DavRequestHead::parse_target(&uri, "/webdav", &origin)
        .expect("request target should parse");
    let request_headers = headers("Destination", "/other/destination.txt");

    let error = DavRequestHead::parse_known_method(
        DavMethod::Move,
        &target,
        &request_headers,
        aster_forge_webdav::wire::headers::DavPropfindDepthPolicy::AllowInfinity,
    )
    .expect_err("Destination must use the request target mount boundary");
    assert_eq!(error.message(), "Destination must stay under WebDAV prefix");
}
