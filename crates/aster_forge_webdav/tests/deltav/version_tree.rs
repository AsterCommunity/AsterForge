//! DAV:version-tree responses: grouping, escaping and output boundaries.

use super::*;

#[test]
fn version_tree_response_groups_success_missing_unknown_and_backend_errors() {
    let request = DavVersionTreeRequest {
        properties: Some(vec![
            dav_property("version-name"),
            dav_property("predecessor-set"),
            dav_property("comment"),
            DavRequestedProperty {
                name: "custom".to_owned(),
                namespace: Some("urn:test".to_owned()),
                prefix: Some("Z".to_owned()),
            },
        ]),
        depth: Depth::Zero,
    };
    let response = version_tree_response(
        &request,
        vec![DavVersionReportItem {
            href: "/versions/1".to_owned(),
            properties: vec![
                DavVersionProperty::text(dav_property("version-name"), "V1"),
                DavVersionProperty::hrefs(
                    dav_property("predecessor-set"),
                    ["/versions/0".to_owned()],
                ),
                DavVersionProperty::backend_error(
                    dav_property("comment"),
                    DavBackendErrorKind::Internal,
                ),
            ],
        }],
    )
    .expect("version-tree response");
    let xml = body_text(&response);
    assert!(xml.contains("HTTP/1.1 200 OK"), "{xml}");
    assert!(xml.contains("HTTP/1.1 404 Not Found"), "{xml}");
    assert!(xml.contains("HTTP/1.1 500 Internal Server Error"), "{xml}");
    assert!(xml.contains("/versions/0"), "{xml}");
    assert!(xml.contains("Z:custom"), "{xml}");
}

#[test]
fn version_tree_response_escapes_text_and_hrefs_and_rejects_invalid_xml_characters() {
    let request = DavVersionTreeRequest {
        properties: Some(vec![
            dav_property("comment"),
            dav_property("predecessor-set"),
        ]),
        depth: Depth::Zero,
    };
    let response = version_tree_response(
        &request,
        vec![DavVersionReportItem {
            href: "/versions/a&b".to_owned(),
            properties: vec![
                DavVersionProperty::text(dav_property("comment"), "<note>&\"'"),
                DavVersionProperty::hrefs(
                    dav_property("predecessor-set"),
                    ["/versions/0?left=1&right=2".to_owned()],
                ),
            ],
        }],
    )
    .expect("escaped version-tree response");
    let xml = body_text(&response);
    assert!(xml.contains("/versions/a&amp;b"), "{xml}");
    assert!(xml.contains("&lt;note&gt;&amp;&quot;&apos;"), "{xml}");
    assert!(xml.contains("/versions/0?left=1&amp;right=2"), "{xml}");
    assert!(!xml.contains("<note>"), "{xml}");
    BorrowedDocument::parse(xml.as_bytes()).expect("response must remain well-formed XML");

    let result = version_tree_response(
        &request,
        vec![DavVersionReportItem {
            href: "/versions/invalid".to_owned(),
            properties: vec![DavVersionProperty::text(
                dav_property("comment"),
                "invalid\u{1}text",
            )],
        }],
    );
    let Err(error) = result else {
        panic!("XML 1.0 forbidden control characters must be rejected");
    };
    assert_eq!(error.kind, DavMultiStatusErrorKind::Xml);
}

#[test]
fn version_tree_response_covers_empty_default_href_sets_and_output_boundaries() {
    let empty_selection = DavVersionTreeRequest {
        properties: Some(Vec::new()),
        depth: Depth::Zero,
    };
    let response = version_tree_response(
        &empty_selection,
        vec![DavVersionReportItem {
            href: "/versions/empty".to_owned(),
            properties: Vec::new(),
        }],
    )
    .expect("empty requested set");
    let xml = body_text(&response);
    assert!(xml.contains("/versions/empty"), "{xml}");
    assert!(xml.contains("<D:prop></D:prop>"), "{xml}");
    assert!(xml.contains("HTTP/1.1 200 OK"), "{xml}");

    let default_request = DavVersionTreeRequest {
        properties: None,
        depth: Depth::Zero,
    };
    let version = DavVersionReportItem {
        href: "/versions/1".to_owned(),
        properties: vec![
            DavVersionProperty::text(dav_property("version-name"), "V1"),
            DavVersionProperty::hrefs(dav_property("predecessor-set"), ["/versions/0".to_owned()]),
            DavVersionProperty::hrefs(
                dav_property("successor-set"),
                ["/versions/2".to_owned(), "/versions/branch".to_owned()],
            ),
            DavVersionProperty::hrefs(dav_property("checkout-set"), ["/working/file".to_owned()]),
        ],
    };
    let response = version_tree_response(&default_request, vec![version.clone()])
        .expect("default property response");
    let xml = body_text(&response);
    for expected in [
        "V1",
        "/versions/0",
        "/versions/2",
        "/versions/branch",
        "/working/file",
    ] {
        assert!(xml.contains(expected), "missing {expected}: {xml}");
    }

    let empty_history =
        version_tree_response(&default_request, Vec::new()).expect("empty version history");
    assert_eq!(empty_history.status, StatusCode::MULTI_STATUS);
    assert!(!body_text(&empty_history).contains("<D:response>"));

    let too_small = DavMultiStatusLimits::new(32, 8, 32, 8);
    let Err(error) = version_tree_response_with_limits(&default_request, vec![version], too_small)
    else {
        panic!("expected output byte limit");
    };
    assert_eq!(error.kind, DavMultiStatusErrorKind::OutputLimitExceeded);
}
