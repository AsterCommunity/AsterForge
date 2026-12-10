//! Contract tests for `WebDAV` XML response writing: property payloads and escaping boundaries.

use aster_forge_webdav::{
    wire::multistatus::{DavMultiStatusLimits, dav_multistatus_bytes},
    wire::xml::DavXmlElement,
    wire::xml::response::{
        DavErrorCondition, DavMultiStatusItem, DavPropStat, dav_element, dav_error_element,
        dav_property_child_element, dav_property_name_element, dav_property_text_element,
        dav_supported_lock_element,
    },
};
use aster_forge_xml::BorrowedDocument;
use http::StatusCode;

fn xml(element: &DavXmlElement) -> String {
    String::from_utf8(element.to_bytes().unwrap()).unwrap()
}

#[test]
fn multistatus_preserves_response_propstat_and_property_order() {
    let output = String::from_utf8(
        dav_multistatus_bytes(
            vec![
                DavMultiStatusItem::properties(
                    "/webdav/a%20b.txt",
                    vec![
                        DavPropStat {
                            status: StatusCode::OK.as_u16(),
                            properties: vec![
                                dav_element("displayname").into(),
                                dav_element("getetag").into(),
                            ],
                            error: None,
                        },
                        DavPropStat {
                            status: StatusCode::NOT_FOUND.as_u16(),
                            properties: vec![dav_element("quota-used-bytes").into()],
                            error: None,
                        },
                    ],
                ),
                DavMultiStatusItem::status("/webdav/locked", StatusCode::LOCKED.as_u16())
                    .with_error(DavErrorCondition::LockTokenSubmitted {
                        href: "/webdav/locked".to_owned(),
                    }),
            ],
            DavMultiStatusLimits::default(),
        )
        .expect("Multi-Status bytes"),
    )
    .expect("UTF-8 XML");
    assert!(output.contains("xmlns:D=\"DAV:\""), "{output}");
    assert!(output.contains("HTTP/1.1 200 OK"), "{output}");
    assert!(output.contains("HTTP/1.1 404 Not Found"), "{output}");
    assert!(output.contains("HTTP/1.1 423 Locked"), "{output}");
    assert!(output.contains("lock-token-submitted"), "{output}");
    assert!(
        output.find("displayname").unwrap() < output.find("getetag").unwrap(),
        "{output}"
    );
    BorrowedDocument::parse(output.as_bytes()).unwrap();
}

#[test]
fn error_documents_cover_every_owned_condition_and_escape_hrefs() {
    let cases = [
        (
            DavErrorCondition::NoExternalEntities,
            "no-external-entities",
        ),
        (
            DavErrorCondition::LockTokenSubmitted {
                href: "/webdav/a?x=1&y=<2>".to_owned(),
            },
            "lock-token-submitted",
        ),
        (
            DavErrorCondition::NoConflictingLock {
                href: "/webdav/a?x=1&y=<2>".to_owned(),
            },
            "no-conflicting-lock",
        ),
        (
            DavErrorCondition::LockTokenMatchesRequestUri,
            "lock-token-matches-request-uri",
        ),
        (
            DavErrorCondition::PropfindFiniteDepth,
            "propfind-finite-depth",
        ),
    ];
    for (condition, expected) in cases {
        let output = xml(&dav_error_element(&condition));
        assert!(output.contains(expected), "{output}");
        assert!(output.contains("xmlns:D=\"DAV:\""), "{output}");
        if matches!(
            condition,
            DavErrorCondition::LockTokenSubmitted { .. }
                | DavErrorCondition::NoConflictingLock { .. }
        ) {
            assert!(output.contains("&amp;"), "{output}");
            assert!(output.contains("&lt;2&gt;"), "{output}");
        }
        BorrowedDocument::parse(output.as_bytes()).unwrap();
    }
}

#[test]
fn supportedlock_has_exclusive_and_shared_write_entries() {
    let output = xml(&dav_supported_lock_element());
    assert_eq!(output.matches("<D:lockentry>").count(), 2, "{output}");
    assert!(output.contains("<D:exclusive"), "{output}");
    assert!(output.contains("<D:shared"), "{output}");
    assert_eq!(output.matches("<D:write").count(), 2, "{output}");
}

#[test]
fn property_builders_preserve_qnames_values_and_namespace_declarations() {
    let dav = aster_forge_webdav::wire::xml::DavRequestedProperty {
        name: "getetag".to_owned(),
        namespace: Some("DAV:".to_owned()),
        prefix: Some("Z".to_owned()),
    };
    let custom = aster_forge_webdav::wire::xml::DavRequestedProperty {
        name: "color".to_owned(),
        namespace: Some("urn:custom".to_owned()),
        prefix: None,
    };
    let plain = aster_forge_webdav::wire::xml::DavRequestedProperty {
        name: "plain".to_owned(),
        namespace: None,
        prefix: None,
    };
    let dav_xml = xml(&dav_property_text_element(&dav, "\"etag&1\""));
    assert!(dav_xml.contains("<Z:getetag"), "{dav_xml}");
    assert!(dav_xml.contains("xmlns:Z=\"DAV:\""), "{dav_xml}");
    assert!(dav_xml.contains("&amp;"), "{dav_xml}");

    let custom_xml = xml(&dav_property_child_element(
        &custom,
        dav_element("collection"),
    ));
    assert!(custom_xml.contains("<A:color"), "{custom_xml}");
    assert!(
        custom_xml.contains("xmlns:A=\"urn:custom\""),
        "{custom_xml}"
    );
    assert!(custom_xml.contains("<D:collection"), "{custom_xml}");
    assert!(xml(&dav_property_name_element(&plain)).contains("<plain"));

    for (reserved, expected_prefix) in [("xml", "A"), ("xmlns", "A")] {
        let requested = aster_forge_webdav::wire::xml::DavRequestedProperty {
            name: "color".to_owned(),
            namespace: Some("urn:custom".to_owned()),
            prefix: Some(reserved.to_owned()),
        };
        let output = xml(&dav_property_name_element(&requested));
        assert!(
            output.contains(&format!("<{expected_prefix}:color")),
            "{output}"
        );
        assert!(
            output.contains(&format!("xmlns:{expected_prefix}=\"urn:custom\"")),
            "{output}"
        );
        assert!(!output.contains(&format!("<{reserved}:color")), "{output}");
    }

    let reserved_dav = aster_forge_webdav::wire::xml::DavRequestedProperty {
        name: "getetag".to_owned(),
        namespace: Some("DAV:".to_owned()),
        prefix: Some("xml".to_owned()),
    };
    assert!(
        xml(&dav_property_name_element(&reserved_dav)).contains("<D:getetag"),
        "reserved DAV prefix should fall back to D"
    );
}
