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
            dav_property_text_element(&dav_property("version-name"), "V1").into(),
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
            dav_property_text_element(&dav_property("value"), "done").into(),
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
            dav_property_text_element(&dav_property("next"), "not-an-href-set").into(),
        ))),
    );
    scalar.set(
        "/a",
        "sibling",
        Ok(Some(DavExpandPropertyValue::Element(
            dav_property_text_element(&dav_property("sibling"), "still-returned").into(),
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
            dav_property_text_element(&dav_property("value"), "x".repeat(256)).into(),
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
    let owner = DavXmlFragment::from_stored(
        br#"<D:owner xmlns:D="DAV:" xmlns:x="urn:x"><x:info kind="principal"><D:href>/principals/alice</D:href></x:info><x:note>kept</x:note><D:href>/principals/missing</D:href></D:owner>"#,
    )
    .expect("owner value");
    let mut provider = ExpandProvider::default();
    provider.set(
        "/doc",
        "owner",
        Ok(Some(DavExpandPropertyValue::Element(owner.into()))),
    );
    provider.set(
        "/principals/alice",
        "displayname",
        Ok(Some(DavExpandPropertyValue::Element(
            dav_property_text_element(&dav_property("displayname"), "Alice").into(),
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

/// Every href below the root of the value is expanded, at any depth and with any prefix, in
/// document order. The root itself is the property, and an element called `href` in another
/// namespace is content.
#[test]
fn rfc3253_3_8_expands_hrefs_at_every_depth_of_a_stored_value() {
    let request = expand_request(
        br#"<D:expand-property xmlns:D="DAV:"><D:property name="href"><D:property name="displayname"/></D:property></D:expand-property>"#,
    );
    let mut provider = ExpandProvider::default();
    for name in ["a", "b", "c"] {
        provider.set(
            &format!("/{name}"),
            "displayname",
            Ok(Some(DavExpandPropertyValue::Element(
                dav_property_text_element(&dav_property("displayname"), name).into(),
            ))),
        );
    }
    let stored = r#"<href xmlns="DAV:" k="1&amp;2"> x <href> /a
</href><l1 xmlns="urn:x"> <l2><D:href xmlns:D="DAV:"><![CDATA[/b]]><D:href>/ignored</D:href></D:href></l2><href>kept</href></l1><E:href xmlns:E="DAV:">/&#99;</E:href> y </href>"#;
    let stored = DavXmlFragment::from_stored(stored.as_bytes()).expect("stored value");
    provider.set(
        "/doc",
        "href",
        Ok(Some(DavExpandPropertyValue::Element(stored.into()))),
    );
    let response = block_on(execute_expand_property(
        &provider,
        "/doc",
        &request,
        DavReportLimits::default(),
        &DavCancellationToken::new(),
    ))
    .expect("expanded response");

    let expanded = |name: &str| {
        format!(
            r#"<D:response xmlns:D="DAV:"><D:href>/{name}</D:href><D:propstat><D:prop><displayname xmlns="DAV:">{name}</displayname></D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>"#
        )
    };
    let expected = format!(
        r#"<href xmlns="DAV:" k="1&amp;2"> x {}<l1 xmlns="urn:x"> <l2>{}</l2><href>kept</href></l1>{} y </href>"#,
        expanded("a"),
        expanded("b"),
        expanded("c")
    );
    let xml = body_text(&response);
    assert!(xml.contains(&expected), "{expected}\n{xml}");
    BorrowedDocument::parse(xml.as_bytes()).expect("well-formed response");
}

/// A value that the server composes can contain stored XML, such as the owner in `lockdiscovery`.
/// Its hrefs are expanded like any other.
#[test]
fn rfc3253_3_8_expands_hrefs_of_stored_xml_inside_a_composed_value() {
    let request = expand_request(
        br#"<D:expand-property xmlns:D="DAV:"><D:property name="lockdiscovery"><D:property name="displayname"/></D:property></D:expand-property>"#,
    );
    let owner = DavXmlFragment::from_stored(
        br#"<Z:owner xmlns:Z="DAV:">me <Z:href>/alice</Z:href></Z:owner>"#,
    )
    .expect("owner");
    let mut lockdiscovery = aster_forge_webdav::wire::xml::response::dav_element("lockdiscovery");
    lockdiscovery.children.push(DavXmlNode::Fragment(owner));
    let mut provider = ExpandProvider::default();
    provider.set(
        "/doc",
        "lockdiscovery",
        Ok(Some(DavExpandPropertyValue::Element(lockdiscovery.into()))),
    );
    provider.set(
        "/alice",
        "displayname",
        Ok(Some(DavExpandPropertyValue::Element(
            dav_property_text_element(&dav_property("displayname"), "Alice").into(),
        ))),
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
        .expect("owner");
    assert_eq!(owner.text().as_deref(), Some("me "));
    assert!(owner.get_child_ns("response", "DAV:").is_some(), "{xml}");
    assert!(owner.get_child_ns("href", "DAV:").is_none(), "{xml}");
}

/// Answers every lookup of `big` with one value and counts those lookups. `members` refers to 256
/// resources.
struct BigValueProvider {
    value: DavExpandPropertyValue,
    lookups: AtomicUsize,
}

impl DavExpandPropertyProvider for BigValueProvider {
    fn property(
        &self,
        _href: &str,
        property: &DavRequestedProperty,
    ) -> impl Future<Output = Result<Option<DavExpandPropertyValue>, DavBackendError>> + Send {
        std::future::ready({
            match property.name.as_str() {
                "big" => {
                    self.lookups.fetch_add(1, Ordering::SeqCst);
                    Ok(Some(self.value.clone()))
                }
                "members" => Ok(Some(DavExpandPropertyValue::Hrefs(
                    (0..256).map(|index| format!("/{index}")).collect(),
                ))),
                _ => Ok(None),
            }
        })
    }
}

fn one_megabyte() -> DavReportLimits {
    DavReportLimits {
        multistatus: DavMultiStatusLimits::new(1_000_000, 8, 4_096, 8_192),
        ..DavReportLimits::default()
    }
}

/// The output limit is one budget for everything a report reads. Ten values of 100,000 bytes use
/// it up, so the other 246 are not looked up.
#[test]
fn expand_property_stops_when_the_values_together_exceed_the_output_limit() {
    let text = "x".repeat(100_000);
    let stored = |content: &str| {
        let xml = format!("<D:big xmlns:D=\"DAV:\">{content}</D:big>");
        DavExpandPropertyValue::Element(
            DavXmlFragment::from_stored(xml.as_bytes())
                .expect("stored value")
                .into(),
        )
    };
    let nested = "<D:property name=\"big\"><D:property name=\"other\"/></D:property>";
    for (selections, value) in [
        ("<D:property name=\"big\"/>".repeat(256), stored(&text)),
        (
            "<D:property name=\"members\"><D:property name=\"big\"/></D:property>".to_owned(),
            stored(&text),
        ),
        // An href with white space around it, which the response does not contain.
        (
            format!("<D:property name=\"members\">{nested}</D:property>"),
            stored(&format!("<D:href>/b{}</D:href>", " ".repeat(100_000))),
        ),
        (nested.repeat(256), stored(&text)),
        (
            nested.repeat(256),
            stored(&format!("{text}<D:href>/b</D:href>")),
        ),
        (
            nested.repeat(256),
            DavExpandPropertyValue::Element(
                dav_property_text_element(&dav_property("big"), text.as_str()).into(),
            ),
        ),
        (
            nested.repeat(256),
            DavExpandPropertyValue::Hrefs(vec![format!("/{text}")]),
        ),
    ] {
        let request = expand_request(
            format!("<D:expand-property xmlns:D=\"DAV:\">{selections}</D:expand-property>")
                .as_bytes(),
        );
        let provider = BigValueProvider {
            value,
            lookups: AtomicUsize::new(0),
        };
        let error = block_on(execute_expand_property(
            &provider,
            "/a",
            &request,
            one_megabyte(),
            &DavCancellationToken::new(),
        ))
        .map(drop)
        .expect_err("more than the output limit");
        assert!(
            matches!(
                &error,
                DavExpandPropertyError::MultiStatus(error)
                    if error.kind == DavMultiStatusErrorKind::OutputLimitExceeded
            ),
            "{error:?}"
        );
        assert_eq!(provider.lookups.load(Ordering::SeqCst), 10);
    }
}

/// A value inside three others is in the response once, so it counts once.
#[test]
fn expand_property_counts_a_nested_value_once() {
    let request = expand_request(
        br#"<D:expand-property xmlns:D="DAV:"><D:property name="next"><D:property name="next"><D:property name="next"><D:property name="big"/></D:property></D:property></D:property></D:expand-property>"#,
    );
    let text = "x".repeat(600_000);
    let stored_next = |href: &str| {
        let xml = format!("<D:next xmlns:D=\"DAV:\"><D:href>{href}</D:href></D:next>");
        DavExpandPropertyValue::Element(
            DavXmlFragment::from_stored(xml.as_bytes())
                .expect("stored value")
                .into(),
        )
    };
    let composed_next = |href: &str| DavExpandPropertyValue::Hrefs(vec![href.to_owned()]);
    let nexts: [&dyn Fn(&str) -> DavExpandPropertyValue; 2] = [&stored_next, &composed_next];
    for next in nexts {
        let mut provider = ExpandProvider::default();
        for (from, to) in [("/a", "/b"), ("/b", "/c"), ("/c", "/d")] {
            provider.set(from, "next", Ok(Some(next(to))));
        }
        provider.set(
            "/d",
            "big",
            Ok(Some(DavExpandPropertyValue::Element(
                dav_property_text_element(&dav_property("big"), text.as_str()).into(),
            ))),
        );
        let response = block_on(execute_expand_property(
            &provider,
            "/a",
            &request,
            one_megabyte(),
            &DavCancellationToken::new(),
        ))
        .expect("the response fits");
        assert_eq!(body_text(&response).matches(&text).count(), 1);
    }
}

/// Both responses fit, so nothing may count twice: a namespace name that is declared once, and
/// quotes, which a writer escapes and a stored value does not.
#[test]
fn expand_property_accepts_a_report_that_fits() {
    let namespace = format!("urn:{}", "x".repeat(600_000));
    let request = expand_request(
        format!(
            "<D:expand-property xmlns:D=\"DAV:\"><D:property name=\"p\" namespace=\"{namespace}\"/></D:expand-property>"
        )
        .as_bytes(),
    );
    let response = block_on(execute_expand_property(
        &ExpandProvider::default(),
        "/a",
        &request,
        one_megabyte(),
        &DavCancellationToken::new(),
    ))
    .expect("the response fits");
    assert_eq!(body_text(&response).matches(&namespace).count(), 1);

    let request = expand_request(
        br#"<D:expand-property xmlns:D="DAV:"><D:property name="value"><D:property name="other"/></D:property></D:expand-property>"#,
    );
    let quotes = "\"".repeat(600_000);
    let stored = format!("<D:value xmlns:D=\"DAV:\">{quotes}<D:href>/b</D:href></D:value>");
    let value = DavXmlFragment::from_stored(stored.as_bytes()).expect("stored value");
    let mut provider = ExpandProvider::default();
    provider.set(
        "/a",
        "value",
        Ok(Some(DavExpandPropertyValue::Element(value.into()))),
    );
    let response = block_on(execute_expand_property(
        &provider,
        "/a",
        &request,
        one_megabyte(),
        &DavCancellationToken::new(),
    ))
    .expect("the response fits");
    assert!(body_text(&response).contains(&quotes));
}

#[test]
fn expand_property_replaces_an_empty_href_between_multibyte_text() {
    let request = expand_request(
        br#"<D:expand-property xmlns:D="DAV:"><D:property name="value"><D:property name="other"/></D:property></D:expand-property>"#,
    );
    let stored = "<D:value xmlns:D=\"DAV:\">é<D:href/>ü</D:value>";
    let value = DavXmlFragment::from_stored(stored.as_bytes()).expect("stored value");
    let mut provider = ExpandProvider::default();
    provider.set(
        "/a",
        "value",
        Ok(Some(DavExpandPropertyValue::Element(value.into()))),
    );
    let response = block_on(execute_expand_property(
        &provider,
        "/a",
        &request,
        DavReportLimits::default(),
        &DavCancellationToken::new(),
    ))
    .expect("expanded response");
    let xml = body_text(&response);
    assert!(
        xml.contains("<D:value xmlns:D=\"DAV:\">é<D:response"),
        "{xml}"
    );
    assert!(xml.contains("</D:response>ü</D:value>"), "{xml}");
}

#[test]
fn expand_property_writes_a_value_without_hrefs_as_it_is_stored() {
    let request = expand_request(
        br#"<D:expand-property xmlns:D="DAV:"><D:property name="value"><D:property name="other"/></D:property></D:expand-property>"#,
    );
    let stored = r#"<D:value k='"' xmlns:D="DAV:"> x </D:value>"#;
    let value = DavXmlFragment::from_stored(stored.as_bytes()).expect("stored value");
    assert_eq!(value.as_str(), stored);
    let mut provider = ExpandProvider::default();
    provider.set(
        "/a",
        "value",
        Ok(Some(DavExpandPropertyValue::Element(value.into()))),
    );
    let response = block_on(execute_expand_property(
        &provider,
        "/a",
        &request,
        DavReportLimits::default(),
        &DavCancellationToken::new(),
    ))
    .expect("expanded response");
    let xml = body_text(&response);
    assert!(xml.contains(stored), "{xml}");
}

/// A response has room for any stored value, but not for every value inside another one.
#[test]
fn values_that_do_not_fit_into_each_other_exceed_the_output_limit() {
    let request = expand_request(
        br#"<D:expand-property xmlns:D="DAV:"><D:property name="value"><D:property name="value"/></D:property></D:expand-property>"#,
    );
    let declarations = (1..128).fold(String::new(), |all, index| {
        format!("{all} xmlns:n{index}=\"urn:n\"")
    });
    let xml = format!("<D:value xmlns:D=\"DAV:\"{declarations}><D:href>/b</D:href></D:value>");
    let value = DavXmlFragment::from_stored(xml.as_bytes()).expect("stored value");
    let mut provider = ExpandProvider::default();
    for href in ["/a", "/b"] {
        provider.set(
            href,
            "value",
            Ok(Some(DavExpandPropertyValue::Element(value.clone().into()))),
        );
    }
    let error = block_on(execute_expand_property(
        &provider,
        "/a",
        &request,
        DavReportLimits::default(),
        &DavCancellationToken::new(),
    ))
    .map(drop)
    .expect_err("more bindings than a response has room for");
    let response = expand_property_error_response(&error).expect("error response");
    assert_eq!(response.status, StatusCode::INSUFFICIENT_STORAGE);
}

/// A request names this namespace in an attribute, so there is no prefix to take from it.
#[test]
fn expand_property_reports_a_missing_property_in_the_xml_namespace() {
    let request = expand_request(
        br#"<D:expand-property xmlns:D="DAV:"><D:property name="note" namespace="http://www.w3.org/XML/1998/namespace"/></D:expand-property>"#,
    );
    for value in [None, Some(DavExpandPropertyValue::Hrefs(Vec::new()))] {
        let mut provider = ExpandProvider::default();
        provider.set("/a", "note", Ok(value));
        let response = block_on(execute_expand_property(
            &provider,
            "/a",
            &request,
            DavReportLimits::default(),
            &DavCancellationToken::new(),
        ))
        .expect("expanded response");
        let xml = body_text(&response);
        assert!(xml.contains("<D:prop><xml:note/></D:prop>"), "{xml}");
    }
}
