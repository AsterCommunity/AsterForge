//! DAV:expand-property execution, limits, cancellation and failure mapping.

use super::*;

#[test]
fn expand_property_executes_nested_success_and_missing_href() {
    let request = expand_request(
        br#"<D:expand-property xmlns:D="DAV:"><D:property name="version-set"><D:property name="version-name"/></D:property></D:expand-property>"#,
    );
    let mut provider = ExpandProvider::default();
    provider.set(
        "/history/1",
        "version-set",
        Ok(Some(DavExpandPropertyValue::Hrefs(vec![
            "/versions/1".to_owned(),
            "/versions/missing".to_owned(),
        ]))),
    );
    provider.set(
        "/versions/1",
        "version-name",
        Ok(Some(DavExpandPropertyValue::Element(
            DavVersionProperty::text(dav_property("version-name"), "V1")
                .result
                .into_value(),
        ))),
    );
    provider.set(
        "/versions/missing",
        "version-name",
        Err(DavBackendError::new(DavBackendErrorKind::NotFound)),
    );
    let response = block_on(execute_expand_property(
        &provider,
        "/history/1",
        &request,
        DavReportLimits::default(),
        &DavCancellationToken::new(),
    ))
    .expect("expanded response");
    let xml = body_text(&response);
    assert!(xml.contains("/versions/1"), "{xml}");
    assert!(xml.contains("V1"), "{xml}");
    assert!(xml.contains("HTTP/1.1 404 Not Found"), "{xml}");
}

trait VersionPropertyResultExt {
    fn into_value(self) -> DavXmlElement;
}

impl VersionPropertyResultExt for aster_forge_webdav::DavVersionPropertyResult {
    fn into_value(self) -> DavXmlElement {
        let aster_forge_webdav::DavVersionPropertyResult::Value(value) = self else {
            panic!("expected value");
        };
        value
    }
}

#[test]
fn expand_property_enforces_cycle_and_resource_limits() {
    let request = expand_request(
        br#"<D:expand-property xmlns:D="DAV:"><D:property name="next"><D:property name="next"/></D:property></D:expand-property>"#,
    );
    let mut cyclic = ExpandProvider::default();
    cyclic.set(
        "/a",
        "next",
        Ok(Some(DavExpandPropertyValue::Hrefs(vec!["/a".to_owned()]))),
    );
    assert!(matches!(
        block_on(execute_expand_property(
            &cyclic,
            "/a",
            &request,
            DavReportLimits::default(),
            &DavCancellationToken::new(),
        )),
        Err(DavExpandPropertyError::Cycle { href }) if href == "/a"
    ));

    let limited = DavReportLimits {
        maximum_expanded_resources: 1,
        ..DavReportLimits::default()
    };
    assert!(matches!(
        block_on(execute_expand_property(
            &cyclic,
            "/a",
            &request,
            limited,
            &DavCancellationToken::new(),
        )),
        Err(DavExpandPropertyError::ResourceLimitExceeded)
    ));

    let mut two_resources = ExpandProvider::default();
    two_resources.set(
        "/a",
        "next",
        Ok(Some(DavExpandPropertyValue::Hrefs(vec!["/b".to_owned()]))),
    );
    let exact_resources = DavReportLimits {
        maximum_expanded_resources: 2,
        ..DavReportLimits::default()
    };
    block_on(execute_expand_property(
        &two_resources,
        "/a",
        &request,
        exact_resources,
        &DavCancellationToken::new(),
    ))
    .expect("exact resource limit");
}

#[test]
fn expand_property_checks_cancellation_before_and_between_backend_lookups() {
    let request = expand_request(
        br#"<D:expand-property xmlns:D="DAV:"><D:property name="next"><D:property name="next"/></D:property></D:expand-property>"#,
    );
    let cyclic = ExpandProvider::default();
    let cancelled = DavCancellationToken::new();
    cancelled.cancel();
    assert!(matches!(
        block_on(execute_expand_property(
            &cyclic,
            "/a",
            &request,
            DavReportLimits::default(),
            &cancelled,
        )),
        Err(DavExpandPropertyError::Cancelled)
    ));

    let cancellation = DavCancellationToken::new();
    let cancelling = CancellingExpandProvider {
        cancellation: cancellation.clone(),
        calls: AtomicUsize::new(0),
    };
    let two = expand_request(
        br#"<D:expand-property xmlns:D="DAV:"><D:property name="one"/><D:property name="two"/></D:expand-property>"#,
    );
    assert!(matches!(
        block_on(execute_expand_property(
            &cancelling,
            "/a",
            &two,
            DavReportLimits::default(),
            &cancellation,
        )),
        Err(DavExpandPropertyError::Cancelled)
    ));
    assert_eq!(cancelling.calls.load(Ordering::SeqCst), 1);
}

#[test]
fn expand_property_preserves_backend_failure_classification() {
    let flat = expand_request(
        br#"<D:expand-property xmlns:D="DAV:"><D:property name="value"/></D:expand-property>"#,
    );
    let mut failing = ExpandProvider::default();
    failing.set(
        "/a",
        "value",
        Err(DavBackendError::new(DavBackendErrorKind::Internal)),
    );
    assert!(matches!(
        block_on(execute_expand_property(
            &failing,
            "/a",
            &flat,
            DavReportLimits::default(),
            &DavCancellationToken::new(),
        )),
        Err(DavExpandPropertyError::Backend(error))
            if error == DavBackendError::new(DavBackendErrorKind::Internal)
    ));
}

#[test]
fn expand_property_enforces_depth_and_property_count_limits() {
    let nested = expand_request(
        br#"<D:expand-property xmlns:D="DAV:"><D:property name="next"><D:property name="next"><D:property name="value"/></D:property></D:property></D:expand-property>"#,
    );
    let mut provider = ExpandProvider::default();
    provider.set(
        "/a",
        "next",
        Ok(Some(DavExpandPropertyValue::Hrefs(vec!["/b".to_owned()]))),
    );
    provider.set(
        "/b",
        "next",
        Ok(Some(DavExpandPropertyValue::Hrefs(vec!["/c".to_owned()]))),
    );
    provider.set(
        "/c",
        "value",
        Ok(Some(DavExpandPropertyValue::Element(
            dav_property_text_element(&dav_property("value"), "done"),
        ))),
    );
    let depth_limited = DavReportLimits {
        maximum_expansion_depth: 1,
        ..DavReportLimits::default()
    };
    assert!(matches!(
        block_on(execute_expand_property(
            &provider,
            "/a",
            &nested,
            depth_limited,
            &DavCancellationToken::new(),
        )),
        Err(DavExpandPropertyError::DepthLimitExceeded)
    ));

    let flat = expand_request(
        br#"<D:expand-property xmlns:D="DAV:"><D:property name="one"/><D:property name="two"/></D:expand-property>"#,
    );
    let exact = DavReportLimits {
        maximum_expanded_properties: 2,
        ..DavReportLimits::default()
    };
    block_on(execute_expand_property(
        &ExpandProvider::default(),
        "/a",
        &flat,
        exact,
        &DavCancellationToken::new(),
    ))
    .expect("exact property limit");
    let one_too_few = DavReportLimits {
        maximum_expanded_properties: 1,
        ..DavReportLimits::default()
    };
    assert!(matches!(
        block_on(execute_expand_property(
            &ExpandProvider::default(),
            "/a",
            &flat,
            one_too_few,
            &DavCancellationToken::new(),
        )),
        Err(DavExpandPropertyError::PropertyLimitExceeded)
    ));
}

#[test]
fn expand_property_reports_non_href_nested_values_and_bounds_output_bytes() {
    let mut scalar = ExpandProvider::default();
    scalar.set(
        "/a",
        "next",
        Ok(Some(DavExpandPropertyValue::Element(
            dav_property_text_element(&dav_property("next"), "not-an-href-set"),
        ))),
    );
    scalar.set(
        "/a",
        "sibling",
        Ok(Some(DavExpandPropertyValue::Element(
            dav_property_text_element(&dav_property("sibling"), "still-returned"),
        ))),
    );
    let invalid_nested = expand_request(
        br#"<D:expand-property xmlns:D="DAV:"><D:property name="next"><D:property name="value"/></D:property><D:property name="sibling"/></D:expand-property>"#,
    );
    let response = block_on(execute_expand_property(
        &scalar,
        "/a",
        &invalid_nested,
        DavReportLimits::default(),
        &DavCancellationToken::new(),
    ))
    .expect("a value without hrefs has nothing to expand");
    let xml = body_text(&response);
    // RFC 3253 §3.8: only DAV:href elements are replaced, so a value without any is returned as
    // it is.
    assert!(!xml.contains("403"), "{xml}");
    assert!(xml.contains("not-an-href-set"), "{xml}");
    assert!(xml.contains("HTTP/1.1 200 OK"), "{xml}");
    assert!(xml.contains("still-returned"), "{xml}");

    let value = expand_request(
        br#"<D:expand-property xmlns:D="DAV:"><D:property name="value"/></D:expand-property>"#,
    );
    let mut large = ExpandProvider::default();
    large.set(
        "/a",
        "value",
        Ok(Some(DavExpandPropertyValue::Element(
            dav_property_text_element(&dav_property("value"), "x".repeat(256)),
        ))),
    );
    let output_limited = DavReportLimits {
        multistatus: DavMultiStatusLimits::new(64, 8, 8, 8),
        ..DavReportLimits::default()
    };
    assert!(matches!(
        block_on(execute_expand_property(
            &large,
            "/a",
            &value,
            output_limited,
            &DavCancellationToken::new(),
        )),
        Err(DavExpandPropertyError::MultiStatus(error))
            if error.kind == DavMultiStatusErrorKind::OutputLimitExceeded
    ));
}

#[test]
fn expand_property_failures_map_before_response_start() {
    for (error, expected) in [
        (
            DavExpandPropertyError::Cycle {
                href: "/a".to_owned(),
            },
            StatusCode::INSUFFICIENT_STORAGE,
        ),
        (
            DavExpandPropertyError::DepthLimitExceeded,
            StatusCode::INSUFFICIENT_STORAGE,
        ),
        (
            DavExpandPropertyError::ResourceLimitExceeded,
            StatusCode::INSUFFICIENT_STORAGE,
        ),
        (
            DavExpandPropertyError::PropertyLimitExceeded,
            StatusCode::INSUFFICIENT_STORAGE,
        ),
        (
            DavExpandPropertyError::Cancelled,
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (
            DavExpandPropertyError::InvalidLimits,
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
    ] {
        let response = expand_property_error_response(&error).expect("failure response");
        assert_eq!(response.status, expected);
        assert_eq!(response.headers.get("Cache-Control").unwrap(), "no-store");
    }

    let backend = expand_property_error_response(&DavExpandPropertyError::Backend(
        DavBackendError::new(DavBackendErrorKind::Forbidden),
    ))
    .expect("backend response");
    assert_eq!(backend.status, StatusCode::FORBIDDEN);

    for (kind, expected) in [
        (
            DavMultiStatusErrorKind::InvalidLimits,
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
        (
            DavMultiStatusErrorKind::ItemLimitExceeded,
            StatusCode::INSUFFICIENT_STORAGE,
        ),
        (
            DavMultiStatusErrorKind::PropertyLimitExceeded,
            StatusCode::INSUFFICIENT_STORAGE,
        ),
        (
            DavMultiStatusErrorKind::InvalidItem,
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
        (
            DavMultiStatusErrorKind::OutputLimitExceeded,
            StatusCode::INSUFFICIENT_STORAGE,
        ),
        (
            DavMultiStatusErrorKind::Cancelled,
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (
            DavMultiStatusErrorKind::Xml,
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
        (
            DavMultiStatusErrorKind::Write,
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
    ] {
        let error = DavExpandPropertyError::MultiStatus(DavMultiStatusError {
            kind,
            progress: DavMultiStatusProgress::default(),
        });
        let response = expand_property_error_response(&error).expect("Multi-Status response");
        assert_eq!(response.status, expected);
        assert_eq!(response.headers.get("Cache-Control").unwrap(), "no-store");
    }

    let multistatus_backend = DavExpandPropertyError::MultiStatus(DavMultiStatusError {
        kind: DavMultiStatusErrorKind::Backend(DavBackendError::new(
            DavBackendErrorKind::Forbidden,
        )),
        progress: DavMultiStatusProgress::default(),
    });
    let response = expand_property_error_response(&multistatus_backend)
        .expect("Multi-Status backend response");
    assert_eq!(response.status, StatusCode::FORBIDDEN);
}

/// RFC 3253 §3.8: with nested DAV:property elements "every DAV:href in the value of the
/// corresponding property is replaced by a DAV:response element"; the rest of the value, its
/// other elements, attributes and text, stays as it was.
#[test]
fn rfc3253_3_8_expands_hrefs_inside_a_structured_value_and_keeps_its_structure() {
    let request = expand_request(
        br#"<D:expand-property xmlns:D="DAV:"><D:property name="owner"><D:property name="displayname"/></D:property></D:expand-property>"#,
    );
    let owner = DavXmlElement::parse(
        br#"<D:owner xmlns:D="DAV:" xmlns:x="urn:x"><x:info kind="principal"><D:href>/principals/alice</D:href></x:info><x:note>kept</x:note><D:href>/principals/missing</D:href></D:owner>"#,
    )
    .expect("owner value");
    let mut provider = ExpandProvider::default();
    provider.set(
        "/doc",
        "owner",
        Ok(Some(DavExpandPropertyValue::Element(owner))),
    );
    provider.set(
        "/principals/alice",
        "displayname",
        Ok(Some(DavExpandPropertyValue::Element(
            dav_property_text_element(&dav_property("displayname"), "Alice"),
        ))),
    );
    provider.set(
        "/principals/missing",
        "displayname",
        Err(DavBackendError::new(DavBackendErrorKind::NotFound)),
    );
    let response = block_on(execute_expand_property(
        &provider,
        "/doc",
        &request,
        DavReportLimits::default(),
        &DavCancellationToken::new(),
    ))
    .expect("expanded response");
    let xml = body_text(&response);
    let document = BorrowedDocument::parse(xml.as_bytes()).expect("well-formed response");
    let owner = document
        .root()
        .descendants()
        .find(|element| element.name() == "owner")
        .expect("owner property");

    let info = owner.get_child_ns("info", "urn:x").expect("structure kept");
    assert_eq!(info.attribute("kind"), Some("principal"));
    let nested = info
        .get_child_ns("response", "DAV:")
        .expect("the href inside info became a response");
    assert!(info.get_child_ns("href", "DAV:").is_none(), "{xml}");
    assert_eq!(
        nested
            .get_child_ns("href", "DAV:")
            .and_then(aster_forge_xml::ElementRef::text)
            .as_deref(),
        Some("/principals/alice")
    );
    assert!(xml.contains("Alice"), "{xml}");
    assert_eq!(
        owner
            .get_child_ns("note", "urn:x")
            .and_then(aster_forge_xml::ElementRef::text)
            .as_deref(),
        Some("kept")
    );
    let missing = owner
        .get_child_ns("response", "DAV:")
        .expect("the direct href became a response");
    assert!(owner.get_child_ns("href", "DAV:").is_none(), "{xml}");
    assert!(
        missing
            .get_child_ns("status", "DAV:")
            .and_then(aster_forge_xml::ElementRef::text)
            .is_some_and(|status| status.contains("404")),
        "{xml}"
    );
    assert!(!xml.contains("403"), "{xml}");
}
