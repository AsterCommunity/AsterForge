//! REPORT parsing, grammar availability and request limits.

#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use super::*;

#[test]
fn version_tree_request_preserves_explicit_properties_qnames_and_depth() {
    let snapshot = report_snapshot(DavVersioningState::CheckedIn);
    let request = plan_report_request_with_limits(
        &snapshot,
        br#"<D:version-tree xmlns:D="DAV:" xmlns:Z="urn:test"><D:prop><Z:custom/><D:version-name/></D:prop></D:version-tree>"#,
        Some(Depth::Infinity),
        DavReportLimits::default(),
    )
    .expect("typed version-tree request");
    let DavReportRequest::VersionTree(request) = request else {
        panic!("expected version-tree request");
    };
    assert_eq!(request.depth, Depth::Infinity);
    assert_eq!(request.properties.as_ref().map(Vec::len), Some(2));
    let custom = &request.properties.expect("explicit properties")[0];
    assert_eq!(custom.name, "custom");
    assert_eq!(custom.namespace.as_deref(), Some("urn:test"));
    assert_eq!(custom.prefix.as_deref(), Some("Z"));

    let default = plan_report_request(&snapshot, br#"<D:version-tree xmlns:D="DAV:"/>"#)
        .expect("default request");
    let DavReportRequest::VersionTree(default) = default else {
        panic!("expected version-tree request");
    };
    assert_eq!(default.depth, Depth::Zero);
    assert!(default.properties.is_none());
}

#[test]
fn expand_property_request_preserves_nested_namespace_selections() {
    let snapshot = report_snapshot(DavVersioningState::CheckedIn);
    let request = plan_report_request(
        &snapshot,
        br#"<D:expand-property xmlns:D="DAV:">
              <D:property name="version-history">
                <D:property name="version-set">
                  <D:property name="creator-displayname"/>
                  <D:property name="custom" namespace="urn:test"/>
                </D:property>
              </D:property>
            </D:expand-property>"#,
    )
    .expect("expand request");
    let DavReportRequest::ExpandProperty(request) = request else {
        panic!("expected expand-property");
    };
    assert_eq!(request.depth, Depth::Zero);
    assert_eq!(request.properties[0].property.name, "version-history");
    assert_eq!(request.properties[0].nested[0].property.name, "version-set");
    assert_eq!(
        request.properties[0].nested[0].nested[1]
            .property
            .namespace
            .as_deref(),
        Some("urn:test")
    );
}

#[test]
fn empty_expand_property_request_produces_an_empty_success_propstat() {
    let request = expand_request(br#"<D:expand-property xmlns:D="DAV:"/>"#);
    let response = block_on(execute_expand_property(
        &ExpandProvider::default(),
        "/resource",
        &request,
        DavReportLimits::default(),
        &DavCancellationToken::new(),
    ))
    .expect("empty expand response");
    let xml = body_text(&response);
    assert!(xml.contains("/resource"), "{xml}");
    assert!(xml.contains("HTTP/1.1 200 OK"), "{xml}");
}

#[test]
fn report_grammar_and_snapshot_availability_fail_closed() {
    let versionable = report_snapshot(DavVersioningState::Versionable);
    assert_eq!(
        plan_report_request(&versionable, br#"<D:version-tree xmlns:D="DAV:"/>"#,),
        Err(DavReportPlanError::NotAvailable {
            report: DavReportType::VersionTree,
        })
    );
    assert!(matches!(
        plan_report_request(&versionable, br#"<D:expand-property xmlns:D="DAV:"/>"#,),
        Ok(DavReportRequest::ExpandProperty(_))
    ));

    let controlled = report_snapshot(DavVersioningState::CheckedIn);
    for body in [
        br#"<D:version-tree xmlns:D="DAV:"><D:prop/><D:prop/></D:version-tree>"#.as_slice(),
        br#"<D:version-tree xmlns:D="DAV:">text</D:version-tree>"#,
        br#"<D:expand-property xmlns:D="DAV:"><D:property/></D:expand-property>"#,
        br#"<D:expand-property xmlns:D="DAV:"><D:property name="bad:name"/></D:expand-property>"#,
        br#"<D:expand-property xmlns:D="DAV:"><D:property name="value" namespace="urn:bad namespace"/></D:expand-property>"#,
        br#"<D:expand-property xmlns:D="DAV:"><D:property name="value" namespace="urn:bad&lt;namespace"/></D:expand-property>"#,
        br#"<D:expand-property xmlns:D="DAV:"><D:property name="value" namespace="urn:bad&quot;namespace"/></D:expand-property>"#,
        br#"<D:expand-property xmlns:D="DAV:"><D:property name="value" namespace="urn:bad&#x7f;namespace"/></D:expand-property>"#,
        br#"<D:expand-property xmlns:D="DAV:"><X:property xmlns:X="urn:x" name="ignored"/></D:expand-property>"#,
        br#"<D:expand-property xmlns:D="DAV:"><D:property name="a"><X:property xmlns:X="urn:x" name="ignored"/></D:property></D:expand-property>"#,
    ] {
        assert_eq!(
            plan_report_request(&controlled, body),
            Err(DavReportPlanError::Xml(DavXmlError::InvalidGrammar))
        );
    }
    assert_eq!(
        plan_report_request(&controlled, br#"<X:version-tree xmlns:X="urn:extension"/>"#,),
        Err(DavReportPlanError::UnknownType {
            namespace: Some("urn:extension".to_owned()),
            name: "version-tree".to_owned(),
        })
    );
    assert_eq!(
        plan_report_request(
            &controlled,
            br#"<!DOCTYPE x [<!ENTITY e SYSTEM "file:///TARGET">]><D:version-tree xmlns:D="DAV:">&e;</D:version-tree>"#,
        ),
        Err(DavReportPlanError::Xml(DavXmlError::ExternalEntity))
    );
}

#[test]
fn report_limits_reject_each_zero_field_and_bound_input_bytes() {
    let snapshot = report_snapshot(DavVersioningState::CheckedIn);
    let valid = bounded_report_limits();
    for limits in [
        DavReportLimits {
            maximum_input_bytes: 0,
            ..valid
        },
        DavReportLimits {
            maximum_xml_depth: 0,
            ..valid
        },
        DavReportLimits {
            maximum_selection_depth: 0,
            ..valid
        },
        DavReportLimits {
            maximum_selection_properties: 0,
            ..valid
        },
        DavReportLimits {
            maximum_expansion_depth: 0,
            ..valid
        },
        DavReportLimits {
            maximum_expanded_resources: 0,
            ..valid
        },
        DavReportLimits {
            maximum_expanded_properties: 0,
            ..valid
        },
    ] {
        assert_eq!(
            plan_report_request_with_limits(
                &snapshot,
                br#"<D:version-tree xmlns:D="DAV:"/>"#,
                None,
                limits,
            ),
            Err(DavReportPlanError::InvalidLimits)
        );
    }

    let limits = DavReportLimits {
        maximum_input_bytes: 16,
        ..valid
    };
    assert_eq!(
        plan_report_request_with_limits(
            &snapshot,
            br#"<D:version-tree xmlns:D="DAV:"/>"#,
            None,
            limits,
        ),
        Err(DavReportPlanError::Xml(DavXmlError::TooLarge))
    );
}

#[test]
fn version_tree_selector_copy_budget_honors_the_caller_limit() {
    let snapshot = report_snapshot(DavVersioningState::CheckedIn);
    let namespace = format!("urn:{}", "n".repeat(256));
    let body = format!(
        "<D:version-tree xmlns:D='DAV:' xmlns:p='{namespace}'><D:prop><p:x/><p:y/></D:prop></D:version-tree>"
    );
    let copied_bytes = 2 * (namespace.len() + "p".len() + "x".len());
    assert!(body.len() < copied_bytes);
    let exact = DavReportLimits {
        maximum_input_bytes: copied_bytes,
        ..bounded_report_limits()
    };
    let request = plan_report_request_with_limits(&snapshot, body.as_bytes(), None, exact)
        .expect("exact selector copy budget should be accepted");
    let DavReportRequest::VersionTree(request) = request else {
        panic!("expected version-tree request");
    };
    assert_eq!(request.properties.unwrap().len(), 2);
    for maximum_input_bytes in [copied_bytes - 1, body.len()] {
        assert_eq!(
            plan_report_request_with_limits(
                &snapshot,
                body.as_bytes(),
                None,
                DavReportLimits {
                    maximum_input_bytes,
                    ..exact
                },
            ),
            Err(DavReportPlanError::Xml(DavXmlError::TooLarge))
        );
    }
    let duplicate = format!(
        "<D:version-tree xmlns:D='DAV:' xmlns:p='{namespace}' xmlns:q='{namespace}'><D:prop><p:x/><q:x/></D:prop></D:version-tree>"
    );
    let request = plan_report_request_with_limits(
        &snapshot,
        duplicate.as_bytes(),
        None,
        DavReportLimits {
            maximum_input_bytes: duplicate.len(),
            ..exact
        },
    )
    .unwrap();
    let DavReportRequest::VersionTree(request) = request else {
        panic!("expected version-tree request");
    };
    let properties = request.properties.unwrap();
    assert_eq!(properties.len(), 1);
    assert_eq!(properties[0].prefix.as_deref(), Some("p"));
}

#[test]
fn report_limits_cover_exact_xml_depth_and_one_over() {
    let snapshot = report_snapshot(DavVersioningState::CheckedIn);
    let valid = bounded_report_limits();
    let two_xml_levels =
        br#"<D:version-tree xmlns:D="DAV:" xmlns:X="urn:x"><X:future/></D:version-tree>"#;
    assert!(
        plan_report_request_with_limits(
            &snapshot,
            two_xml_levels,
            None,
            DavReportLimits {
                maximum_xml_depth: 2,
                ..valid
            },
        )
        .is_ok()
    );
    assert_eq!(
        plan_report_request_with_limits(
            &snapshot,
            two_xml_levels,
            None,
            DavReportLimits {
                maximum_xml_depth: 1,
                ..valid
            },
        ),
        Err(DavReportPlanError::Xml(DavXmlError::TooDeep))
    );
}

#[test]
fn report_limits_cover_selection_depth_and_property_count_boundaries() {
    let snapshot = report_snapshot(DavVersioningState::CheckedIn);
    let valid = bounded_report_limits();
    let three_selection_levels = br#"<D:expand-property xmlns:D="DAV:"><D:property name="a"><D:property name="b"><D:property name="c"/></D:property></D:property></D:expand-property>"#;
    assert!(
        plan_report_request_with_limits(
            &snapshot,
            three_selection_levels,
            None,
            DavReportLimits {
                maximum_selection_depth: 3,
                ..valid
            },
        )
        .is_ok()
    );
    assert_eq!(
        plan_report_request_with_limits(
            &snapshot,
            three_selection_levels,
            None,
            DavReportLimits {
                maximum_selection_depth: 2,
                ..valid
            },
        ),
        Err(DavReportPlanError::Xml(DavXmlError::TooDeep))
    );

    let two_properties = br#"<D:expand-property xmlns:D="DAV:"><D:property name="a"/><D:property name="b"/></D:expand-property>"#;
    let exact = DavReportLimits {
        maximum_selection_properties: 2,
        ..valid
    };
    assert!(plan_report_request_with_limits(&snapshot, two_properties, None, exact).is_ok());
    let one_too_few = DavReportLimits {
        maximum_selection_properties: 1,
        ..valid
    };
    assert_eq!(
        plan_report_request_with_limits(&snapshot, two_properties, None, one_too_few),
        Err(DavReportPlanError::Xml(DavXmlError::TooLarge))
    );
}

#[test]
fn report_errors_map_xml_unknown_and_unavailable_categories() {
    let invalid_limits =
        report_plan_error_response(&DavReportPlanError::InvalidLimits, &ReportResponsePolicy)
            .expect("invalid limits response");
    assert_eq!(invalid_limits.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        invalid_limits.headers.get("Cache-Control").unwrap(),
        "no-store"
    );
    assert_eq!(body_text(&invalid_limits), "");

    let invalid = report_plan_error_response(
        &DavReportPlanError::Xml(DavXmlError::Malformed),
        &ReportResponsePolicy,
    )
    .expect("invalid response");
    assert_eq!(invalid.status, StatusCode::BAD_REQUEST);
    assert_eq!(invalid.headers.get("Cache-Control").unwrap(), "no-store");

    let unsupported = report_plan_error_response(
        &DavReportPlanError::UnknownType {
            namespace: Some("urn:extension".to_owned()),
            name: "future".to_owned(),
        },
        &ReportResponsePolicy,
    )
    .expect("unknown response");
    assert_eq!(unsupported.status, StatusCode::UNPROCESSABLE_ENTITY);

    let unavailable = report_plan_error_response(
        &DavReportPlanError::NotAvailable {
            report: DavReportType::VersionTree,
        },
        &ReportResponsePolicy,
    )
    .expect("unavailable response");
    assert_eq!(unavailable.status, StatusCode::CONFLICT);

    let external = report_plan_error_response(
        &DavReportPlanError::Xml(DavXmlError::ExternalEntity),
        &ReportResponsePolicy,
    )
    .expect("external entity response");
    assert_eq!(external.status, StatusCode::FORBIDDEN);
    assert!(body_text(&external).contains("no-external-entities"));
}
