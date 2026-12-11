//! Dead-property precedence, PROPPATCH boundaries and materialization byte limits.

use super::*;

#[test]
fn allprop_prefers_live_values_over_duplicate_dead_properties() {
    let snapshot = live_snapshot();
    let values = Values {
        dead: vec![
            DavProp {
                name: "displayname".to_owned(),
                prefix: Some("D".to_owned()),
                namespace: Some("DAV:".to_owned()),
                xml: Some(br#"<D:displayname xmlns:D="DAV:">stale</D:displayname>"#.to_vec()),
            },
            DavProp {
                name: "color".to_owned(),
                prefix: Some("x".to_owned()),
                namespace: Some("urn:test".to_owned()),
                xml: Some(br#"<x:color xmlns:x="urn:test">blue</x:color>"#.to_vec()),
            },
        ],
        ..Values::default()
    };
    let item = build_live_propfind_item(
        "/documents/".to_owned(),
        &snapshot,
        &DavPropfindRequest::AllProp { include: vec![] },
        &values,
        aster_forge_webdav::methods::property::DavPropertyMaterializationLimits::default(),
    )
    .expect("allprop item");
    assert_eq!(
        property_names(&item, 200)
            .iter()
            .filter(|name| **name == "displayname")
            .count(),
        1
    );
    let xml = String::from_utf8(
        property_element(&item, 200, "displayname")
            .to_bytes()
            .expect("displayname XML"),
    )
    .expect("UTF-8 displayname XML");
    assert!(xml.contains("documents"), "{xml}");
    assert!(!xml.contains("stale"), "{xml}");
}

#[test]
fn standard_live_properties_are_protected_but_unknown_dead_properties_are_not() {
    let snapshot = live_snapshot();
    assert_eq!(
        live_property_protection(&snapshot, &dav_property("quota-used-bytes")),
        DavPropertyProtection::Protected
    );
    assert_eq!(
        live_property_protection(&snapshot, &dav_property("getetag")),
        DavPropertyProtection::Protected
    );
    assert_eq!(
        live_property_protection(&snapshot, &property("color", Some("urn:test"), Some("x"))),
        DavPropertyProtection::Writable
    );

    let mut acl = DavCapabilityDeclaration::new(
        DavResourceState::Principal,
        DavMethodSet::from_methods(&[DavMethod::Options]),
    );
    acl.compliance.class1 = true;
    acl.extensions = DavExtensionSet::from_packages(&[DavExtensionPackage::AccessControl]);
    let acl = plan_capabilities::<Unlimited>(acl).expect("ACL snapshot");
    for product_selectable in ["group-member-set", "owner", "group"] {
        assert_eq!(
            live_property_protection(&acl, &dav_property(product_selectable)),
            DavPropertyProtection::Writable,
            "RFC 3744 leaves {product_selectable} protection to the server"
        );
    }
}

#[test]
fn atomic_proppatch_and_response_helpers_preserve_existing_error_boundaries() {
    let success = plan_atomic_proppatch([
        DavPropertyProtection::Writable,
        DavPropertyProtection::Writable,
    ]);
    assert!(success.apply);
    assert_eq!(
        success.outcomes,
        [
            DavProppatchOutcome::Status(StatusCode::OK),
            DavProppatchOutcome::Status(StatusCode::OK)
        ]
    );

    let rejected = plan_atomic_proppatch([
        DavPropertyProtection::Writable,
        DavPropertyProtection::Protected,
        DavPropertyProtection::Writable,
    ]);
    assert!(!rejected.apply);
    assert_eq!(
        rejected.outcomes,
        [
            DavProppatchOutcome::Status(StatusCode::FAILED_DEPENDENCY),
            DavProppatchOutcome::Protected,
            DavProppatchOutcome::Status(StatusCode::FAILED_DEPENDENCY),
        ]
    );

    let item = build_proppatch_item(
        "/documents/".to_owned(),
        [(
            DavProppatchOutcome::Status(StatusCode::OK),
            dav_property_name_element(&property("color", Some("urn:test"), Some("x"))),
        )],
    );
    let multistatus = property_multistatus_response(vec![item]).expect("multistatus");
    assert_eq!(multistatus.status, StatusCode::MULTI_STATUS);

    let finite = propfind_finite_depth_response().expect("finite depth response");
    assert_eq!(finite.status, StatusCode::FORBIDDEN);
    let DavResponseBody::Bytes(body) = finite.body else {
        panic!("finite depth should contain XML");
    };
    assert!(String::from_utf8_lossy(&body).contains("propfind-finite-depth"));

    let propfind = propfind_xml_error_response(DavXmlError::InvalidGrammar).expect("error");
    assert_eq!(propfind.status, StatusCode::BAD_REQUEST);
    let proppatch = proppatch_xml_error_response(DavXmlError::TooLarge).expect("error");
    assert_eq!(proppatch.status, StatusCode::PAYLOAD_TOO_LARGE);
}

#[test]
fn system_time_boundary_for_last_modified_is_reported_only_when_requested() {
    struct ExtremeTime(Meta);
    impl DavLivePropertyValueSnapshot for ExtremeTime {
        type Metadata = Meta;

        fn metadata(&self) -> Option<&Meta> {
            Some(&self.0)
        }

        fn display_name(&self) -> Option<&str> {
            Some("safe")
        }
    }
    let extreme_time = ExtremeTime(Meta {
        modified: Some(
            SystemTime::UNIX_EPOCH
                .checked_sub(Duration::from_secs(1))
                .expect("one second before the Unix epoch is representable"),
        ),
        ..Meta::default()
    });
    let snapshot = live_snapshot();
    build_live_propfind_item(
        "/documents/".to_owned(),
        &snapshot,
        &DavPropfindRequest::Prop(vec![dav_property("displayname")]),
        &extreme_time,
        aster_forge_webdav::methods::property::DavPropertyMaterializationLimits::default(),
    )
    .expect("unrequested invalid date must not fail");
    assert_eq!(
        build_live_propfind_item(
            "/documents/".to_owned(),
            &snapshot,
            &DavPropfindRequest::Prop(vec![dav_property("getlastmodified")]),
            &extreme_time,
            aster_forge_webdav::methods::property::DavPropertyMaterializationLimits::default()
        ),
        Err(DavLivePropertyError::InvalidRepresentation {
            property: DavLiveProperty::GetLastModified,
        })
    );
}

#[test]
fn explicit_propfind_deduplicates_requested_values_and_missing_names() {
    let values = Values {
        display_name: "large value".repeat(1024),
        ..Values::default()
    };
    let request = DavPropfindRequest::Prop(vec![
        dav_property("displayname"),
        dav_property("displayname"),
        dav_property("missing"),
        dav_property("missing"),
    ]);
    let item = build_live_propfind_item(
        "/".into(),
        &live_snapshot(),
        &request,
        &values,
        aster_forge_webdav::methods::property::DavPropertyMaterializationLimits::default(),
    )
    .unwrap();
    assert_eq!(
        item.propstats
            .iter()
            .map(|group| group.properties.len())
            .sum::<usize>(),
        2
    );
}

#[test]
fn propfind_materialization_has_exact_property_and_byte_boundaries() {
    use aster_forge_webdav::methods::property::{
        DavPropertyMaterializationLimits, build_live_propfind_item,
    };
    let values = Values::default();
    let request =
        DavPropfindRequest::Prop(vec![dav_property("displayname"), dav_property("getetag")]);
    let limits = DavPropertyMaterializationLimits {
        maximum_bytes: 4096,
        maximum_properties: 2,
    };
    assert!(
        build_live_propfind_item("/".into(), &live_snapshot(), &request, &values, limits).is_ok()
    );
    let limits = DavPropertyMaterializationLimits {
        maximum_properties: 1,
        ..limits
    };
    assert!(
        build_live_propfind_item("/".into(), &live_snapshot(), &request, &values, limits).is_err()
    );
    let limits = DavPropertyMaterializationLimits {
        maximum_bytes: 1,
        ..limits
    };
    assert!(
        build_live_propfind_item("/".into(), &live_snapshot(), &request, &values, limits).is_err()
    );
}

#[test]
fn property_byte_limit_has_a_stable_exact_boundary_and_no_sticky_failure() {
    use aster_forge_webdav::methods::property::DavPropertyMaterializationLimits;
    let values = Values::default();
    let request = DavPropfindRequest::Prop(vec![dav_property("displayname")]);
    let snapshot = live_snapshot();
    let mut lower = 1;
    let mut upper = 4096;
    while lower < upper {
        let middle = lower + (upper - lower) / 2;
        let result = build_live_propfind_item(
            "/".into(),
            &snapshot,
            &request,
            &values,
            DavPropertyMaterializationLimits {
                maximum_bytes: middle,
                maximum_properties: 1,
            },
        );
        if result.is_ok() {
            upper = middle;
        } else {
            lower = middle + 1;
        }
    }
    for (bytes, accepted) in [
        (lower - 1, false),
        (lower, true),
        (lower + 1, true),
        (0, false),
        (lower, true),
    ] {
        let result = build_live_propfind_item(
            "/".into(),
            &snapshot,
            &request,
            &values,
            DavPropertyMaterializationLimits {
                maximum_bytes: bytes,
                maximum_properties: 1,
            },
        );
        assert_eq!(result.is_ok(), accepted, "bytes={bytes}");
    }
}
