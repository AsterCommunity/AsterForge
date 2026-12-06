//! PROPFIND selection, `allprop`/`propname` and value groups read from one snapshot.

use super::*;

#[test]
fn creation_date_uses_rfc3339_utc_format() {
    assert_eq!(
        format_creation_date(UNIX_EPOCH + Duration::from_secs(784_111_777)),
        "1994-11-06T08:49:37+00:00"
    );
}

#[test]
fn requirements_select_value_groups_without_per_property_backend_calls() {
    let snapshot = live_snapshot();
    assert_eq!(
        live_property_requirements(
            &snapshot,
            &DavPropfindRequest::Prop(vec![dav_property("quota-used-bytes")]),
        ),
        DavLivePropertyRequirements {
            quota: true,
            ..DavLivePropertyRequirements::default()
        }
    );
    assert_eq!(
        live_property_requirements(
            &snapshot,
            &DavPropfindRequest::Prop(vec![property("color", Some("urn:test"), Some("x"))]),
        ),
        DavLivePropertyRequirements {
            dead_properties: true,
            ..DavLivePropertyRequirements::default()
        }
    );
    let allprop =
        live_property_requirements(&snapshot, &DavPropfindRequest::AllProp { include: vec![] });
    assert!(allprop.metadata);
    assert!(allprop.dead_properties);
    assert!(allprop.current_principal);
    assert!(!allprop.extension_values);
    assert!(!allprop.quota, "quota is excluded from default allprop");

    let allprop_include = live_property_requirements(
        &snapshot,
        &DavPropfindRequest::AllProp {
            include: vec![
                dav_property("quota-used-bytes"),
                dav_property("sync-token"),
                dav_property("add-member"),
                dav_property("comment"),
            ],
        },
    );
    assert!(allprop_include.quota);
    assert!(allprop_include.sync_token);
    assert!(allprop_include.add_member);
    assert!(allprop_include.extension_values);

    assert_eq!(
        live_property_requirements(&snapshot, &DavPropfindRequest::PropName),
        DavLivePropertyRequirements {
            metadata: true,
            locks: true,
            dead_properties: true,
            quota: true,
            current_principal: true,
            sync_token: true,
            add_member: true,
            extension_values: true,
        }
    );

    assert_eq!(
        live_property_requirements(
            &snapshot,
            &DavPropfindRequest::Prop(vec![
                dav_property("displayname"),
                dav_property("supportedlock"),
                dav_property("quota-used-bytes"),
                dav_property("current-user-principal"),
                dav_property("sync-token"),
                dav_property("add-member"),
                dav_property("comment"),
                property("unknown", Some("urn:test"), Some("x")),
            ]),
        ),
        DavLivePropertyRequirements {
            metadata: true,
            // supportedlock comes from the snapshot, not from lock records (RFC 4918 §15.10).
            locks: false,
            dead_properties: true,
            quota: true,
            current_principal: true,
            sync_token: true,
            add_member: true,
            extension_values: true,
        }
    );
}

#[test]
fn value_snapshot_defaults_are_empty() {
    let values = DefaultValues;
    let metadata = values.metadata();
    assert!(metadata.creation_date.is_none());
    assert!(metadata.display_name.is_none());
    assert!(metadata.content_language.is_none());
    assert!(metadata.content_length.is_none());
    assert!(metadata.content_type.is_none());
    assert!(metadata.etag.is_none());
    assert!(metadata.last_modified.is_none());
    assert_eq!(values.active_locks(), []);
    assert_eq!(values.dead_properties(), []);
    assert!(values.quota().is_none());
    assert!(values.current_principal().is_none());
    assert!(values.sync_token().is_none());
    assert!(values.add_member_href().is_none());
    assert!(values.extension_value(DavLiveProperty::Acl).is_none());
}

#[test]
fn propfind_request_labels_cover_all_selectors() {
    assert_eq!(
        propfind_request_label(&DavPropfindRequest::AllProp { include: vec![] }),
        "allprop"
    );
    assert_eq!(
        propfind_request_label(&DavPropfindRequest::PropName),
        "propname"
    );
    assert_eq!(
        propfind_request_label(&DavPropfindRequest::Prop(vec![])),
        "prop"
    );
}

#[test]
fn disabled_standard_extension_name_can_still_resolve_as_a_dead_property() {
    let mut declaration = DavCapabilityDeclaration::new(
        DavResourceState::File,
        DavMethodSet::from_methods(&[DavMethod::Options, DavMethod::Propfind]),
    );
    declaration.compliance.class1 = true;
    let snapshot = plan_capabilities(declaration).expect("class 1 snapshot");
    let request = DavPropfindRequest::Prop(vec![dav_property("quota-used-bytes")]);
    assert_eq!(
        live_property_requirements(&snapshot, &request),
        DavLivePropertyRequirements {
            dead_properties: true,
            ..DavLivePropertyRequirements::default()
        }
    );
    let values = Values {
        dead: vec![DavProp {
            name: "quota-used-bytes".to_owned(),
            prefix: Some("D".to_owned()),
            namespace: Some("DAV:".to_owned()),
            xml: Some(
                br#"<D:quota-used-bytes xmlns:D="DAV:">custom</D:quota-used-bytes>"#.to_vec(),
            ),
        }],
        ..Values::default()
    };
    let item = build_live_propfind_item(
        "/file".to_owned(),
        &snapshot,
        &request,
        &values,
        aster_forge_webdav::DavPropertyMaterializationLimits::default(),
    )
    .expect("dead property with disabled standard name");
    assert_eq!(property_names(&item, 200), ["quota-used-bytes"]);
    assert_eq!(property_names(&item, 404), [] as [&str; 0]);
}

#[test]
fn allprop_excludes_expensive_rfc_properties_and_include_restores_them() {
    let snapshot = live_snapshot();
    let values = Values::default();
    let allprop = build_live_propfind_item(
        "/documents/".to_owned(),
        &snapshot,
        &DavPropfindRequest::AllProp { include: vec![] },
        &values,
        aster_forge_webdav::DavPropertyMaterializationLimits::default(),
    )
    .expect("allprop item");
    let names = property_names(&allprop, 200);
    assert!(names.contains(&"displayname"));
    assert!(names.contains(&"resourcetype"));
    assert!(names.contains(&"current-user-principal"));
    assert!(names.contains(&"color"));
    for excluded in [
        "quota-used-bytes",
        "quota-available-bytes",
        "sync-token",
        "add-member",
        "supported-method-set",
        "supported-live-property-set",
        "supported-report-set",
        "supported-query-grammar-set",
        "comment",
        "getcontentlanguage",
    ] {
        assert!(
            !names.contains(&excluded),
            "unexpected allprop property {excluded}"
        );
    }

    let included = build_live_propfind_item(
        "/documents/".to_owned(),
        &snapshot,
        &DavPropfindRequest::AllProp {
            include: vec![
                dav_property("displayname"),
                dav_property("quota-used-bytes"),
                dav_property("sync-token"),
                dav_property("comment"),
                dav_property("getcontentlanguage"),
            ],
        },
        &values,
        aster_forge_webdav::DavPropertyMaterializationLimits::default(),
    )
    .expect("allprop include item");
    let ok = property_names(&included, 200);
    assert!(ok.contains(&"quota-used-bytes"));
    assert!(ok.contains(&"sync-token"));
    assert!(ok.contains(&"comment"));
    assert_eq!(ok.iter().filter(|name| **name == "displayname").count(), 1);
    assert_eq!(property_names(&included, 404), ["getcontentlanguage"]);

    let invalid_principal = Values {
        current_principal: Some("not a principal URL".to_owned()),
        ..Values::default()
    };
    assert_eq!(
        build_live_propfind_item(
            "/documents/".to_owned(),
            &snapshot,
            &DavPropfindRequest::AllProp { include: vec![] },
            &invalid_principal,
            aster_forge_webdav::DavPropertyMaterializationLimits::default()
        ),
        Err(DavLivePropertyError::InvalidRepresentation {
            property: DavLiveProperty::CurrentUserPrincipal,
        })
    );
}

#[test]
fn propname_uses_dynamic_quota_and_metadata_definition_rules() {
    let snapshot = live_snapshot();
    let values = Values {
        quota: Some(DavQuotaSnapshot {
            used_bytes: 400,
            available_bytes: None,
        }),
        ..Values::default()
    };
    let item = build_live_propfind_item(
        "/documents/".to_owned(),
        &snapshot,
        &DavPropfindRequest::PropName,
        &values,
        aster_forge_webdav::DavPropertyMaterializationLimits::default(),
    )
    .expect("propname item");
    let names = property_names(&item, 200);
    assert!(names.contains(&"quota-used-bytes"));
    assert!(!names.contains(&"quota-available-bytes"));
    assert!(!names.contains(&"getcontentlanguage"));
    assert!(names.contains(&"sync-token"));
    assert!(names.contains(&"current-user-principal"));
    assert!(names.contains(&"add-member"));
    assert!(names.contains(&"comment"));
    assert!(
        !names.contains(&"checked-in"),
        "enabled packages do not make an undefined property exist"
    );
    assert!(names.contains(&"color"));
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "The test verifies QName preservation and namespace closure across one explicit-property response."
)]
fn explicit_properties_group_success_and_missing_with_requested_qnames() {
    let snapshot = live_snapshot();
    let mut extension = dav_property_text_element(&dav_property("comment"), "project files");
    extension
        .namespaces
        .insert("stale".to_owned(), "urn:stale".to_owned());
    extension
        .namespaces
        .insert("keep".to_owned(), "urn:attribute".to_owned());
    extension
        .namespaces
        .insert("child".to_owned(), "urn:child".to_owned());
    extension
        .namespaces
        .insert("meta".to_owned(), "urn:metadata".to_owned());
    extension
        .attributes
        .insert("keep:flag".to_owned(), "yes".to_owned());
    let mut child = DavXmlElement::new("child:value");
    child
        .attributes
        .insert("meta:kind".to_owned(), "nested".to_owned());
    extension.children.push(DavXmlNode::Element(child));
    let values = Values {
        quota: Some(DavQuotaSnapshot {
            used_bytes: 400,
            available_bytes: None,
        }),
        extensions: vec![(DavLiveProperty::Comment, extension)],
        ..Values::default()
    };
    let item = build_live_propfind_item(
        "/documents/".to_owned(),
        &snapshot,
        &DavPropfindRequest::Prop(vec![
            property("displayname", Some("DAV:"), Some("client")),
            property("comment", Some("DAV:"), Some("client")),
            dav_property("quota-used-bytes"),
            dav_property("quota-available-bytes"),
            dav_property("getcontentlanguage"),
            property("color", Some("urn:test"), Some("custom")),
            property("missing", Some("urn:test"), Some("custom")),
        ]),
        &values,
        aster_forge_webdav::DavPropertyMaterializationLimits::default(),
    )
    .expect("explicit property item");
    assert_eq!(
        property_names(&item, 200),
        ["displayname", "comment", "quota-used-bytes", "color"]
    );
    assert_eq!(
        property_names(&item, 404),
        ["quota-available-bytes", "getcontentlanguage", "missing"]
    );
    let client_xml = String::from_utf8(
        property_element(&item, 200, "comment")
            .to_bytes()
            .expect("client-prefixed property XML"),
    )
    .expect("UTF-8 client property XML");
    assert!(client_xml.contains("<client:comment"), "{client_xml}");
    assert!(client_xml.contains("xmlns:client=\"DAV:\""), "{client_xml}");
    assert!(!client_xml.contains("urn:stale"), "{client_xml}");
    assert!(
        client_xml.contains("xmlns:keep=\"urn:attribute\""),
        "{client_xml}"
    );
    assert!(client_xml.contains("<child:value"), "{client_xml}");
    assert!(client_xml.contains("meta:kind=\"nested\""), "{client_xml}");
    assert!(
        client_xml.contains("xmlns:child=\"urn:child\""),
        "{client_xml}"
    );
    assert!(
        client_xml.contains("xmlns:meta=\"urn:metadata\""),
        "{client_xml}"
    );
    let custom_xml = String::from_utf8(
        property_element(&item, 200, "color")
            .to_bytes()
            .expect("custom-prefixed property XML"),
    )
    .expect("UTF-8 custom property XML");
    assert!(custom_xml.contains("<custom:color"), "{custom_xml}");
    assert!(
        custom_xml.contains("xmlns:custom=\"urn:test\""),
        "{custom_xml}"
    );
    assert_eq!(
        property_element(&item, 200, "displayname")
            .prefix
            .as_deref(),
        Some("client")
    );
    assert_eq!(
        property_element(&item, 200, "color").prefix.as_deref(),
        Some("custom")
    );

    let default_namespace_item = build_live_propfind_item(
        "/documents/".to_owned(),
        &snapshot,
        &DavPropfindRequest::Prop(vec![property("comment", Some("DAV:"), None)]),
        &values,
        aster_forge_webdav::DavPropertyMaterializationLimits::default(),
    )
    .expect("default-namespace live property");
    let default_namespace_xml = String::from_utf8(
        property_element(&default_namespace_item, 200, "comment")
            .to_bytes()
            .expect("default-namespace property XML"),
    )
    .expect("UTF-8 default-namespace property XML");
    assert!(
        default_namespace_xml.contains("<comment"),
        "{default_namespace_xml}"
    );
    assert!(
        default_namespace_xml.contains("xmlns=\"DAV:\""),
        "{default_namespace_xml}"
    );
}
